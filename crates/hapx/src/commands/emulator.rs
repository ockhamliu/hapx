mod catalog;
mod forward;
mod image;
mod instance;
mod license;
mod runtime;
#[cfg(test)]
mod testing;

use anyhow::{Context as _, Result};
use clap::{Args, Subcommand, ValueEnum};
use clap_complete::ArgValueCompleter;

use crate::{cli::JsonArgs, context::Context, output, process};

use forward::{
    action, action_owned, battery_action_args, geolocation_action_args, scene_action_args,
    sensor_action_args,
};
use image::{
    complete_available_image_versions, complete_downloaded_image_versions, download_image,
    image_list_args, remove_image, render_image_list,
};
use instance::{
    complete_emulators, create_emulator, default_names, ensure_name_available, list,
    remove_emulator,
};
use runtime::{
    START_TIMEOUT, StartProgress, available_hdc_port, emulator_start_state, launch_emulator,
    running_emulators, stop_emulator, wait_for_emulator, warn_if_snapshot_unavailable,
};

pub fn handle(args: EmulatorArgs, context: &Context) -> Result<()> {
    if context.verbose {
        for line in context.proxy.describe() {
            crate::output::detail(context, line);
        }
    }
    let tc = context.toolchain()?;
    let binary = tc.emulator();
    match args.command {
        EmulatorCommand::List(args) => list(context, &tc.hdc(), args),
        EmulatorCommand::Start(args) => {
            let names = default_names(args.names)?;
            let hdc = tc.hdc();
            let sdk = tc.root.join("sdk");
            let mut license_handled = false;
            for name in names {
                let state = emulator_start_state(context, &binary, &sdk, &name)?;
                if state.running || running_emulators(context, &hdc)?.contains_key(&name) {
                    output::status(
                        context,
                        output::Status::Finished,
                        format_args!("emulator '{name}' already running"),
                    );
                    continue;
                }
                runtime::ensure_detached_proxy_supported(context)?;
                if !license_handled {
                    license::accept_start_agreements_if_requested(
                        context,
                        &binary,
                        &sdk,
                        args.accept_agreements,
                    )?;
                    license_handled = true;
                }
                if args.boot_mode == Some(BootMode::Snapshot) {
                    warn_if_snapshot_unavailable(context, &name, state.snapshot);
                }
                let hdc_port = available_hdc_port(&name)?;
                let hdc_endpoint = format!("127.0.0.1:{hdc_port}");
                let startup_stderr =
                    launch_emulator(context, &binary, &sdk, &name, args.boot_mode, hdc_port)?;
                let mut progress = StartProgress::new(context, &name);
                match wait_for_emulator(context, &hdc, &name, &hdc_endpoint, &mut progress)
                    .with_context(|| format!("failed while waiting for emulator '{name}'"))?
                {
                    Some(_) => progress.finish(),
                    None => {
                        progress.finish_without_hdc();
                        output::warning(
                            context,
                            format_args!(
                                "emulator '{name}' did not appear in HDC within {} seconds",
                                START_TIMEOUT.as_secs()
                            ),
                        );
                        if !startup_stderr.is_empty() {
                            output::detail(
                                context,
                                format_args!("startup stderr:\n{startup_stderr}"),
                            );
                        }
                    }
                }
            }
            Ok(())
        }
        EmulatorCommand::Stop(args) => {
            let hdc = tc.hdc();
            let sdk = tc.root.join("sdk");
            for name in default_names(args.names)? {
                stop_emulator(context, &binary, &hdc, &sdk, &name)?;
            }
            Ok(())
        }
        EmulatorCommand::Create(args) => {
            let sdk = tc.root.join("sdk");
            ensure_name_available(context, &binary, &sdk, &args.name)?;
            create_emulator(context, &binary, &sdk, &args)
        }
        EmulatorCommand::Remove(args) => {
            let sdk = tc.root.join("sdk");
            remove_emulator(context, &binary, &sdk, &args.name)
        }
        EmulatorCommand::Image(args) => {
            let sdk = tc.root.join("sdk");
            match args.command {
                EmulatorImageCommand::Download(args) => {
                    download_image(context, &binary, &sdk, &args)
                }
                EmulatorImageCommand::Remove(args) => remove_image(context, &binary, &sdk, &args),
                EmulatorImageCommand::List(args) => {
                    let values = image_list_args(&args);
                    let output = process::capture_with_env(
                        context,
                        &binary,
                        &values,
                        [("DEVECO_SDK_HOME", sdk.as_os_str())],
                    )?;
                    render_image_list(&output, args.json)
                }
            }
        }
        EmulatorCommand::Shake(args) => action(context, &binary, &args.target, &["-shake"]),
        EmulatorCommand::Power(args) => action(context, &binary, &args.target, &["-power"]),
        EmulatorCommand::Rotate(args) => action(
            context,
            &binary,
            &args.target,
            &[
                "-rotation",
                match args.direction {
                    HorizontalDirection::Left => "left",
                    HorizontalDirection::Right => "right",
                },
            ],
        ),
        EmulatorCommand::Volume(args) => action(
            context,
            &binary,
            &args.target,
            &[
                "-volume",
                match args.direction {
                    VerticalDirection::Up => "up",
                    VerticalDirection::Down => "down",
                },
            ],
        ),
        EmulatorCommand::Fold(args) => action(
            context,
            &binary,
            &args.target,
            &["-foldedState", &args.state],
        ),
        EmulatorCommand::Battery(args) => action_owned(
            context,
            &binary,
            &args.target,
            &battery_action_args(&args.action)?,
        ),
        EmulatorCommand::Geolocation(args) => {
            let values = geolocation_action_args(&args.action)?;
            action_owned(context, &binary, &args.target, &values)
        }
        EmulatorCommand::Scene(args) => action_owned(
            context,
            &binary,
            &args.target,
            &scene_action_args(args.scene),
        ),
        EmulatorCommand::Sensor(args) => {
            let values = sensor_action_args(&args.action)?;
            action_owned(context, &binary, &args.target, &values)
        }
    }
}

fn device_type(value: DeviceType) -> &'static str {
    match value {
        DeviceType::Phone => "phone",
        DeviceType::Foldable => "foldable",
        DeviceType::Widefold => "widefold",
        DeviceType::Triplefold => "triplefold",
        DeviceType::Tablet => "tablet",
        DeviceType::TwoInOne => "2in1",
        DeviceType::Wearable => "wearable",
        DeviceType::Tv => "tv",
    }
}
fn parse_bool(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

#[derive(Args, Debug)]
pub struct EmulatorArgs {
    #[command(subcommand)]
    pub command: EmulatorCommand,
}
#[derive(Subcommand, Debug)]
pub enum EmulatorCommand {
    /// List configured emulator instances
    List(JsonArgs),
    /// Start one or more emulator instances
    Start(EmulatorStartArgs),
    /// Stop one or more emulator instances
    Stop(NamesArgs),
    /// Create an emulator instance
    Create(EmulatorCreateArgs),
    /// Remove an emulator instance
    Remove(EmulatorRemoveArgs),
    /// Manage emulator images
    Image(EmulatorImageArgs),
    /// Shake an emulator instance
    Shake(TargetArgs),
    /// Change emulator power state
    Power(TargetArgs),
    /// Rotate an emulator display
    Rotate(RotateArgs),
    /// Change emulator volume
    Volume(VolumeArgs),
    /// Fold or unfold an emulator device
    Fold(FoldArgs),
    /// Change emulator battery state
    Battery(BatteryArgs),
    /// Set emulator geolocation
    Geolocation(GeolocationArgs),
    /// Run a predefined emulator scene
    Scene(SceneArgs),
    /// Set emulator sensor values
    Sensor(SensorArgs),
}
#[derive(Args, Debug)]
pub struct NamesArgs {
    #[arg(add = ArgValueCompleter::new(complete_emulators))]
    pub names: Vec<String>,
}
#[derive(Args, Debug)]
pub struct EmulatorStartArgs {
    /// Accept the HarmonyOS agreements required to start the emulator
    #[arg(long)]
    pub accept_agreements: bool,
    #[arg(add = ArgValueCompleter::new(complete_emulators))]
    pub names: Vec<String>,
    /// Boot mode for the start. Defaults to a cold boot that keeps data.
    /// `snapshot` loads the state saved by the last graceful stop;
    /// `coldboot` cold-boots keeping data; `wipe-data` cold-boots and clears
    /// user data.
    #[arg(long, value_enum)]
    pub boot_mode: Option<BootMode>,
}
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootMode {
    /// Load the snapshot saved on the last graceful stop (DevEco "Quick Boot")
    Snapshot,
    /// Plain cold boot, keeping user data
    Coldboot,
    /// Cold boot with user data wiped; any saved snapshot is invalidated
    WipeData,
}
#[derive(Args, Debug)]
pub struct TargetArgs {
    #[arg(long, required = true, add = ArgValueCompleter::new(complete_emulators))]
    pub target: String,
}
#[derive(Args, Debug)]
pub struct EmulatorCreateArgs {
    pub name: String,
    #[arg(long, required = true, value_enum)]
    pub device_type: DeviceType,
    /// Image version: the numeric software version from
    /// `hapx emulator image list` (for example `6.1.0.126`) or the full
    /// upstream OS version (for example `HarmonyOS 6.1.1(24)`); hapx maps
    /// either to the OS name the emulator tool accepts
    #[arg(long, required = true, add = ArgValueCompleter::new(complete_downloaded_image_versions))]
    pub os_version: String,
    /// Enable the snapshot (hot-boot) capability. When enabled the instance
    /// archives its state on a graceful stop, so a later
    /// `start --boot-mode snapshot` (DevEco "Quick Boot") can load it.
    /// Accepts `--enable-snapshot` or `--enable-snapshot=false`; when omitted
    /// the emulator default applies.
    #[arg(long, num_args = 0..=1, default_missing_value = "true", action = clap::ArgAction::Set)]
    pub enable_snapshot: Option<bool>,
    #[arg(long)]
    pub force: bool,
}
#[derive(Args, Debug)]
pub struct EmulatorRemoveArgs {
    #[arg(add = ArgValueCompleter::new(complete_emulators))]
    pub name: String,
}
#[derive(Args, Debug)]
pub struct EmulatorImageArgs {
    #[command(subcommand)]
    pub command: EmulatorImageCommand,
}
#[derive(Subcommand, Debug)]
pub enum EmulatorImageCommand {
    /// Download an emulator image
    Download(ImageVersionArgs),
    /// Remove an emulator image
    Remove(ImageRemoveArgs),
    /// List available emulator images
    List(ImageListArgs),
}
#[derive(Args, Debug)]
pub struct ImageVersionArgs {
    #[arg(long, required = true, value_enum)]
    pub device_type: DeviceType,
    /// Image version: the numeric software version from
    /// `hapx emulator image list --all` (for example `6.1.0.126`) or the full
    /// upstream OS version (for example `HarmonyOS 6.1.1(24)`); hapx maps
    /// either to the OS name the emulator tool accepts
    #[arg(long, required = true, add = ArgValueCompleter::new(complete_available_image_versions))]
    pub os_version: String,
    /// Download again even when the image is already downloaded
    #[arg(long)]
    pub force: bool,
    /// Accept the HarmonyOS agreements required to download images;
    /// the upstream tool persists the acceptance
    #[arg(long)]
    pub accept_agreements: bool,
}
#[derive(Args, Debug)]
pub struct ImageRemoveArgs {
    #[arg(long, required = true, value_enum)]
    pub device_type: DeviceType,
    /// Image version: the numeric software version from
    /// `hapx emulator image list` (for example `6.1.0.126`) or the full
    /// upstream OS version (for example `HarmonyOS 6.1.1(24)`); hapx maps
    /// either to the OS name the emulator tool accepts
    #[arg(long, required = true, add = ArgValueCompleter::new(complete_downloaded_image_versions))]
    pub os_version: String,
}
#[derive(Args, Debug)]
pub struct ImageListArgs {
    /// Filter by device type
    #[arg(long, value_enum)]
    pub device_type: Option<DeviceType>,
    /// Include images that are not installed locally
    #[arg(long)]
    pub all: bool,
    #[command(flatten)]
    pub json: JsonArgs,
}
#[derive(Args, Debug)]
pub struct RotateArgs {
    #[arg(long, add = ArgValueCompleter::new(complete_emulators))]
    pub target: String,
    #[arg(value_enum)]
    pub direction: HorizontalDirection,
}
#[derive(Args, Debug)]
pub struct VolumeArgs {
    #[arg(long, add = ArgValueCompleter::new(complete_emulators))]
    pub target: String,
    #[arg(value_enum)]
    pub direction: VerticalDirection,
}
#[derive(Args, Debug)]
pub struct FoldArgs {
    #[arg(long, add = ArgValueCompleter::new(complete_emulators))]
    pub target: String,
    pub state: String,
}
#[derive(Args, Debug)]
pub struct BatteryArgs {
    #[arg(long, required = true, add = ArgValueCompleter::new(complete_emulators))]
    pub target: String,
    #[command(flatten)]
    pub action: BatteryAction,
}
#[derive(Args, Debug)]
#[group(id = "battery-action", required = true, multiple = false)]
pub struct BatteryAction {
    #[arg(long)]
    pub level: Option<u8>,
    #[arg(long, value_enum)]
    pub status: Option<BatteryStatus>,
}
#[derive(Args, Debug)]
pub struct GeolocationArgs {
    #[arg(long, required = true, add = ArgValueCompleter::new(complete_emulators))]
    pub target: String,
    #[command(flatten)]
    pub action: GeolocationAction,
}
#[derive(Args, Debug)]
#[group(id = "geolocation-action", required = true, multiple = true)]
pub struct GeolocationAction {
    #[arg(long)]
    pub longitude: Option<f64>,
    #[arg(long)]
    pub latitude: Option<f64>,
    #[arg(long)]
    pub altitude: Option<f64>,
    #[arg(long)]
    pub direction: Option<f64>,
}
#[derive(Args, Debug)]
pub struct SceneArgs {
    #[arg(long, add = ArgValueCompleter::new(complete_emulators))]
    pub target: String,
    #[arg(value_enum)]
    pub scene: Scene,
}
#[derive(Args, Debug)]
pub struct SensorArgs {
    #[arg(long, required = true, add = ArgValueCompleter::new(complete_emulators))]
    pub target: String,
    #[command(flatten)]
    pub action: SensorAction,
}
#[derive(Args, Debug)]
#[group(id = "sensor-action", required = true, multiple = false)]
pub struct SensorAction {
    /// Light sensor (0 to 100000)
    #[arg(long)]
    pub light_intensity: Option<f64>,
    /// Steps sensor (integer 0 to 100000)
    #[arg(long)]
    pub steps: Option<u64>,
    /// Heartrate sensor (0 to 255)
    #[arg(long)]
    pub heartrate: Option<u64>,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum HorizontalDirection {
    Left,
    Right,
}
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerticalDirection {
    Up,
    Down,
}
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatteryStatus {
    Charging,
    Discharging,
}
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scene {
    #[value(name = "outdoorRunning")]
    OutdoorRunning,
    #[value(name = "outdoorCycling")]
    OutdoorCycling,
    #[value(name = "drivingNavigation")]
    DrivingNavigation,
}
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceType {
    Phone,
    Foldable,
    Widefold,
    Triplefold,
    Tablet,
    #[value(name = "2in1")]
    TwoInOne,
    Wearable,
    Tv,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_types_map_to_emulator_cli_values() {
        assert_eq!(device_type(DeviceType::Phone), "phone");
        assert_eq!(device_type(DeviceType::Foldable), "foldable");
        assert_eq!(device_type(DeviceType::Widefold), "widefold");
        assert_eq!(device_type(DeviceType::Triplefold), "triplefold");
        assert_eq!(device_type(DeviceType::Tablet), "tablet");
        assert_eq!(device_type(DeviceType::TwoInOne), "2in1");
        assert_eq!(device_type(DeviceType::Wearable), "wearable");
        assert_eq!(device_type(DeviceType::Tv), "tv");
    }
}
