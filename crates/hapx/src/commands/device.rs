use std::ffi::OsStr;

use crate::{cli::JsonArgs, completion::complete, context::Context, device, output};
use anyhow::Result;
use clap::{Args, Subcommand};
use clap_complete::{ArgValueCompleter, CompletionCandidate};

pub(super) fn complete_devices(current: &OsStr) -> Vec<CompletionCandidate> {
    complete(current, crate::device::completion_targets())
}

pub fn device(args: DeviceArgs, context: &Context) -> Result<()> {
    match args.command {
        DeviceCommand::List(args) => {
            let structured =
                output::JsonOutput::new(DEVICE_FIELDS, args.json, args.jq, "device list")?;
            let hdc = context.toolchain()?.hdc();
            let devices = device::connected_devices(context, &hdc)?;
            render_devices(&devices, structured, true)
        }
        DeviceCommand::View(args) => {
            let structured = output::JsonOutput::new(
                DEVICE_FIELDS,
                args.json.json,
                args.json.jq,
                "device view",
            )?;
            let hdc = context.toolchain()?.hdc();
            let selected = device::connected_device(context, &hdc, args.target.as_deref())?;
            render_devices(&[selected], structured, false)
        }
    }
}

const DEVICE_FIELDS: &[output::Field] = &[
    output::field("name", "string", "Device display name"),
    output::field("serial", "string", "Device serial"),
    output::field("kind", "string", "Device kind"),
    output::field("deviceType", "string", "Device type"),
    output::field("osVersion", "string", "Reported OS version"),
];

fn render_devices(
    devices: &[device::ConnectedDevice],
    structured: Option<output::JsonOutput>,
    list: bool,
) -> Result<()> {
    let value = serde_json::to_value(devices)?;
    match structured {
        Some(output) => output::result(output.format(&value)?),
        None => {
            if devices.is_empty() {
                output::result("No devices found.\n");
            } else {
                output::result(format_devices(devices, list)?);
            }
        }
    }
    Ok(())
}

fn format_devices(devices: &[device::ConnectedDevice], list: bool) -> Result<String> {
    if devices.is_empty() {
        return Ok("No devices found.\n".to_owned());
    }
    let rows = devices
        .iter()
        .map(|d| {
            vec![
                d.name.clone(),
                d.serial.clone(),
                d.kind.clone(),
                d.device_type.clone(),
                d.os_version.clone(),
            ]
        })
        .collect::<Vec<_>>();
    let headers = &["NAME", "SERIAL", "KIND", "DEVICE TYPE", "OS VERSION"];
    if list {
        Ok(format!("{}\n", output::table(headers, &rows)))
    } else {
        Ok(output::records(headers, &rows))
    }
}

#[derive(Args, Debug)]
pub struct DeviceArgs {
    #[command(subcommand)]
    pub command: DeviceCommand,
}
#[derive(Subcommand, Debug)]
pub enum DeviceCommand {
    /// List connected devices
    List(JsonArgs),
    /// Show detailed device information
    View(DeviceViewArgs),
}
#[derive(Args, Debug)]
pub struct DeviceViewArgs {
    /// Target device name or serial
    #[arg(short = 't', long, add = ArgValueCompleter::new(complete_devices))]
    pub target: Option<String>,
    #[command(flatten)]
    pub json: JsonArgs,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(name: &str, serial: &str) -> device::ConnectedDevice {
        device::ConnectedDevice {
            name: name.to_owned(),
            serial: serial.to_owned(),
            kind: "device".to_owned(),
            device_type: "phone".to_owned(),
            os_version: "6.0".to_owned(),
        }
    }

    #[test]
    fn device_output_formats_json_empty_and_text_results() {
        let devices = [device("Phone", "serial-1")];
        let value = serde_json::to_value(&devices).unwrap();

        let json = output::JsonOutput::new(DEVICE_FIELDS, true, None, "device list")
            .unwrap()
            .expect("--json requests structured output");
        let rendered = json.format(&value).unwrap();
        assert!(rendered.contains("\"name\": \"Phone\""));
        assert!(rendered.contains("\"serial\": \"serial-1\""));
        assert!(rendered.ends_with('\n'));

        assert_eq!(format_devices(&[], true).unwrap(), "No devices found.\n");

        let list = format_devices(&devices, true).unwrap();
        assert!(list.contains("NAME"));
        assert!(list.contains("SERIAL"));
        assert_eq!(list.lines().count(), 2);
        assert_eq!(
            list.lines()
                .nth(1)
                .unwrap()
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["Phone", "serial-1", "device", "phone", "6.0"]
        );
        assert!(list.ends_with('\n'));
        let table = format_devices(&devices, false).unwrap();
        assert_eq!(
            table,
            "Phone\nserial: serial-1\nkind: device\ndevice-type: phone\nos-version: 6.0\n"
        );
    }
}
