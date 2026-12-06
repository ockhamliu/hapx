use std::{collections::VecDeque, path::Path};

use anyhow::{Context as _, Result, bail};

use crate::{context::Context, output, process};

use super::image::{
    image_download_target, looks_like_image_download_progress, parse_image_download_progress,
};
use super::runtime::{daemon_tmp_path, instance_tmp_path};
use super::{BatteryAction, BatteryStatus, GeolocationAction, Scene, SensorAction};

/// Resolve a streamed emulator command: finish with a unified status on a
/// clean exit, or surface the emulator's stderr and output tail on failure.
pub(super) fn finish_emulator_command(
    result: Result<String>,
    progress: output::Progress,
    tail: VecDeque<String>,
    finish: impl FnOnce(output::Progress),
) -> Result<()> {
    match result {
        Ok(stderr) => {
            if stderr.trim().is_empty() {
                finish(progress);
                Ok(())
            } else {
                // Some emulator versions report errors on stderr while exiting
                // 0, so a clean exit with stderr is still a failure.
                progress.clear();
                bail!("{}", stderr.trim())
            }
        }
        Err(error) => {
            progress.clear();
            Err(emulator_output_context(error, tail))
        }
    }
}

/// Attach the emulator's own output tail to a failure that was raised before a
/// command result could be assembled, so the caller still sees what the
/// emulator printed on stdout.
pub(super) fn emulator_output_context(
    error: anyhow::Error,
    tail: VecDeque<String>,
) -> anyhow::Error {
    if tail.is_empty() {
        error
    } else {
        error.context(format!(
            "emulator output:\n{}",
            tail.iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        ))
    }
}

/// Route one emulator output piece to the unified progress renderer or the
/// console, keeping the emulator's own formatting out of the terminal.
pub(super) fn emit_piece(
    piece: &str,
    progress: &output::Progress,
    message: &str,
    context: &Context,
    tail: &mut VecDeque<String>,
    target: &mut Option<String>,
) {
    if let Some((position, length)) = parse_image_download_progress(piece) {
        progress.set_bytes_progress(output::ProgressStatus::Fetching, message, position, length);
    } else if let Some(path) = image_download_target(piece) {
        output::detail(context, format_args!("image target: {path}"));
        *target = Some(path);
    } else {
        // A segment that carries transfer figures but does not parse means the
        // emulator changed its format: say so instead of leaving the bar stuck
        // on the spinner with no explanation.
        if looks_like_image_download_progress(piece) {
            output::detail(
                context,
                format_args!("unparsed emulator progress segment: {piece}"),
            );
        }
        forward_emulator_notice(piece, tail);
    }
}

/// Keep a short tail of emulator notices for failure reporting, hiding the
/// emulator's raw formatting.
pub(super) fn forward_emulator_notice(piece: &str, tail: &mut VecDeque<String>) {
    if !piece.trim().is_empty() {
        tail.push_back(piece.to_owned());
        if tail.len() > 8 {
            tail.pop_front();
        }
    }
}

/// Splits emulator output into pieces delimited by `\r` or `\n` so in-place
/// progress segments arrive one at a time.
pub(super) struct EmulatorLineScanner {
    buffer: Vec<u8>,
}

impl EmulatorLineScanner {
    pub(super) fn new() -> Self {
        Self { buffer: Vec::new() }
    }

    /// Append a chunk and return the complete pieces it contains.
    pub(super) fn feed(&mut self, chunk: &[u8]) -> Vec<String> {
        self.buffer.extend_from_slice(chunk);
        let mut pieces = Vec::new();
        let mut start = 0;
        for index in 0..self.buffer.len() {
            if matches!(self.buffer[index], b'\r' | b'\n') {
                pieces.push(String::from_utf8_lossy(&self.buffer[start..index]).into_owned());
                start = index + 1;
            }
        }
        self.buffer.drain(..start);
        pieces
    }

    /// Flush the trailing piece that arrived without a delimiter.
    pub(super) fn finish(&mut self) -> Option<String> {
        let piece = String::from_utf8_lossy(&self.buffer).into_owned();
        self.buffer.clear();
        if piece.is_empty() { None } else { Some(piece) }
    }
}

pub(super) fn battery_action_args(args: &BatteryAction) -> Result<Vec<String>> {
    if let Some(level) = args.level {
        if level > 100 {
            bail!("battery level must be between 0 and 100");
        }
        return Ok(vec!["-battery".into(), level.to_string()]);
    }
    let status = args.status.context("battery level or status is required")?;
    Ok(vec![
        "-batteryStatus".into(),
        // The emulator validates this flag as the integer 1 (charging) or 0.
        match status {
            BatteryStatus::Charging => "1",
            BatteryStatus::Discharging => "0",
        }
        .into(),
    ])
}

pub(super) fn geolocation_action_args(args: &GeolocationAction) -> Result<Vec<String>> {
    // The emulator's GPS action is `-gps`; `-geolocation` is not a flag it knows.
    let mut values = vec!["-gps".to_owned()];
    for (flag, value, min, max, field) in [
        ("-longitude", args.longitude, -180.0, 180.0, "longitude"),
        ("-latitude", args.latitude, -90.0, 90.0, "latitude"),
        ("-altitude", args.altitude, -10000.0, 10000.0, "altitude"),
        ("-bearing", args.direction, 0.0, 359.99, "bearing"),
    ] {
        if let Some(value) = value {
            validate(value, min, max, field)?;
            values.extend([flag.into(), value.to_string()]);
        }
    }
    Ok(values)
}

pub(super) fn sensor_action_args(args: &SensorAction) -> Result<Vec<String>> {
    // `-sensor` accepts exactly `-light`, `-steps` and `-heartrate`; humidity and
    // temperature have no emulator flag in this tool version.
    let mut values = vec!["-sensor".to_owned()];
    if let Some(value) = args.light_intensity {
        validate(value, 0.0, 100000.0, "light-intensity")?;
        values.extend(["-light".into(), value.to_string()]);
    }
    if let Some(value) = args.steps {
        validate_integer(value, 0, 100000, "steps")?;
        values.extend(["-steps".into(), value.to_string()]);
    }
    if let Some(value) = args.heartrate {
        validate_integer(value, 0, 255, "heartrate")?;
        values.extend(["-heartrate".into(), value.to_string()]);
    }
    Ok(values)
}

pub(super) fn scene_action_args(scene: Scene) -> Vec<String> {
    vec![
        match scene {
            Scene::OutdoorRunning => "-outdoorRunning",
            Scene::OutdoorCycling => "-outdoorCycling",
            Scene::DrivingNavigation => "-drivingNavigation",
        }
        .to_owned(),
    ]
}

pub(super) fn action(context: &Context, binary: &Path, target: &str, args: &[&str]) -> Result<()> {
    action_owned(
        context,
        binary,
        target,
        &args.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>(),
    )
}
pub(super) fn action_owned(
    context: &Context,
    binary: &Path,
    target: &str,
    args: &[String],
) -> Result<()> {
    action_owned_in(context, binary, target, args, &daemon_tmp_path())
}

fn action_owned_in(
    context: &Context,
    binary: &Path,
    target: &str,
    args: &[String],
    root: &Path,
) -> Result<()> {
    // The emulator resolves its control socket below TMPDIR. hapx starts an
    // instance with TMPDIR pointing at its private scratch directory; older hapx
    // versions used the shared root and an instance started outside hapx uses
    // the caller's default. Try the layouts that exist, then the default.
    let instance = instance_tmp_path(root, target);
    let mut candidates: Vec<Option<&Path>> = Vec::new();
    if instance.is_dir() {
        candidates.push(Some(&instance));
    }
    if root.is_dir() {
        candidates.push(Some(root));
    }
    candidates.push(None);

    let mut last = None;
    for tmp in candidates {
        match run_action(context, binary, target, args, tmp) {
            Ok(()) => return Ok(()),
            Err(error) => {
                if !emulator_action_missing_instance(&format!("{error:#}")) {
                    return Err(error);
                }
                last = Some(error);
            }
        }
    }
    Err(last.expect("the default candidate always runs"))
}

fn run_action(
    context: &Context,
    binary: &Path,
    target: &str,
    args: &[String],
    tmp: Option<&Path>,
) -> Result<()> {
    let mut spec = process::CommandSpec::new(binary)
        .args(action_args(target, args))
        .named("Emulator");
    if let Some(tmp) = tmp {
        spec = spec.env("TMPDIR", tmp).env("TMP", tmp).env("TEMP", tmp);
    }
    // This emulator version reports some action failures on stdout while exiting
    // 0 (a stopped instance is the common case), so capture both streams instead
    // of trusting the exit status.
    let mut stdout = String::new();
    let stderr = match process::run_streaming_spec(context, &spec, |chunk| {
        stdout.push_str(&String::from_utf8_lossy(chunk));
    }) {
        Ok(stderr) => stderr,
        Err(error) => {
            let tail = stdout.lines().map(str::to_owned).collect();
            return Err(emulator_output_context(error, tail));
        }
    };
    let stderr = stderr.trim();
    if !stderr.is_empty() {
        bail!("{stderr}");
    }
    let output = stdout.trim();
    if emulator_action_failed(output) {
        bail!("emulator '{target}' did not run the action: {output}");
    }
    Ok(())
}

fn emulator_action_missing_instance(message: &str) -> bool {
    let normalized = message.to_ascii_lowercase();
    normalized.contains("not started")
        || normalized.contains("does not exist")
        || normalized.contains("not exists")
}

fn emulator_action_failed(output: &str) -> bool {
    let normalized = output.to_ascii_lowercase();
    normalized.contains("failed")
        || normalized.contains("not started")
        || normalized.contains("does not exist")
        || normalized.contains("not exists")
}

pub(super) fn action_args(target: &str, args: &[String]) -> Vec<String> {
    let mut values = vec!["-instance".into(), target.into()];
    values.extend_from_slice(args);
    values
}
fn validate(value: f64, min: f64, max: f64, field: &str) -> Result<()> {
    if !value.is_finite() || value < min || value > max {
        bail!("{field} must be between {min} and {max}");
    }
    Ok(())
}
fn validate_integer(value: u64, min: u64, max: u64, field: &str) -> Result<()> {
    if value < min || value > max {
        bail!("{field} must be between {min} and {max}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::fs;

    use super::super::testing::context;
    use super::*;

    #[test]
    fn download_line_scanner_splits_pieces_across_chunk_boundaries() {
        let mut scanner = EmulatorLineScanner::new();
        assert_eq!(scanner.feed(b"6.5% (1/2 bytes)"), Vec::<String>::new());
        let pieces = scanner.feed(b"\rThe image is downloaded successfully.\n");
        assert_eq!(
            pieces.iter().map(String::as_str).collect::<Vec<_>>(),
            ["6.5% (1/2 bytes)", "The image is downloaded successfully."]
        );
        assert_eq!(scanner.finish(), None);

        assert_eq!(scanner.feed(b"tail"), Vec::<String>::new());
        assert_eq!(scanner.finish(), Some("tail".to_owned()));
        assert_eq!(scanner.finish(), None);
    }

    #[test]
    fn emit_piece_routes_progress_targets_and_tail_lines() {
        let progress =
            output::Progress::spinner(&context(), output::ProgressStatus::Fetching, "image");
        let mut tail = VecDeque::new();
        let mut target = None;

        emit_piece(
            "6.5% (154664191/2368047697 bytes)",
            &progress,
            "image 'HarmonyOS 6.1.1(24)' (phone)",
            &context(),
            &mut tail,
            &mut target,
        );
        assert!(tail.is_empty());
        assert!(target.is_none());

        emit_piece(
            "the image will be download to /probe/system-image/",
            &progress,
            "image",
            &context(),
            &mut tail,
            &mut target,
        );
        assert_eq!(target.as_deref(), Some("/probe/system-image"));

        emit_piece(
            "unexpected notice",
            &progress,
            "image",
            &context(),
            &mut tail,
            &mut target,
        );
        assert_eq!(tail, ["unexpected notice"]);

        // A segment that carries transfer figures but no longer parses still
        // goes to the failure tail, and keeps the parenthesised counts shape so
        // it is classified and diagnosed instead of leaving an unexplained
        // stalled bar.
        emit_piece(
            "6.5% (1/2 MB)",
            &progress,
            "image",
            &context(),
            &mut tail,
            &mut target,
        );
        assert_eq!(tail, ["unexpected notice", "6.5% (1/2 MB)"]);
        progress.clear();
    }

    /// A trimmed but byte-accurate excerpt of what `Emulator -install` wrote to
    /// **stdout** on this machine (`api-26.0.0.105-ide-26.0.0.851`) while
    /// transferring the phone image: the target line, then in-place `\r`
    /// segments. Progress is stdout; the SDK-agreement stall that keeps the
    /// download from starting on an unaccepted machine is tracked in.
    const RECORDED_DOWNLOAD_STDOUT: &[u8] = b"the image will be download to /Users/user/Huawei/Sdk/system-image/HarmonyOS-7.0.0/phone_all_arm/\n\r0.0% (15597/2313181590 bytes)\r6.5% (154664191/2368047697 bytes)\r99.2% (2295315693/2313181590 bytes)\n";

    #[test]
    fn recorded_emulator_stream_drives_the_bytes_bar_and_reports_its_target() {
        let progress =
            output::Progress::spinner(&context(), output::ProgressStatus::Fetching, "image");
        let mut scanner = EmulatorLineScanner::new();
        let mut tail = VecDeque::new();
        let mut target = None;
        let mut parsed = Vec::new();

        for piece in scanner.feed(RECORDED_DOWNLOAD_STDOUT) {
            if let Some(progress) = parse_image_download_progress(&piece) {
                parsed.push(progress);
            }
            emit_piece(
                &piece,
                &progress,
                "emulator image '7.0.0.107' (phone)",
                &context(),
                &mut tail,
                &mut target,
            );
        }

        assert_eq!(
            parsed,
            [
                (15597, 2313181590),
                (154664191, 2368047697),
                (2295315693, 2313181590),
            ]
        );
        assert_eq!(
            target.as_deref(),
            Some("/Users/user/Huawei/Sdk/system-image/HarmonyOS-7.0.0/phone_all_arm")
        );
        // Every recorded piece was either progress or the target line, so the
        // bytes never leak into the terminal or the failure tail.
        assert!(tail.is_empty(), "{tail:?}");
        assert_eq!(scanner.finish(), None);
        progress.clear();
    }

    #[test]
    fn a_progress_segment_arriving_without_a_delimiter_is_flushed_at_finish() {
        let progress =
            output::Progress::spinner(&context(), output::ProgressStatus::Fetching, "image");
        let mut scanner = EmulatorLineScanner::new();
        let mut tail = VecDeque::new();
        let mut target = None;

        // The emulator's last in-place segment can arrive without a trailing
        // newline; it must still reach the bar rather than being dropped.
        assert_eq!(
            scanner
                .feed(b"\r100.0% (2368047697/2368047697 bytes)")
                .len(),
            1
        );
        let tail_piece = scanner.finish().expect("the trailing segment must flush");
        assert_eq!(
            parse_image_download_progress(&tail_piece),
            Some((2368047697, 2368047697))
        );
        emit_piece(
            &tail_piece,
            &progress,
            "image",
            &context(),
            &mut tail,
            &mut target,
        );
        assert!(tail.is_empty(), "{tail:?}");
        progress.clear();
    }

    #[test]
    fn emulator_notices_keep_a_short_tail() {
        let mut tail = VecDeque::new();

        forward_emulator_notice("  ", &mut tail);
        assert!(tail.is_empty());

        for index in 0..10 {
            forward_emulator_notice(&format!("notice {index}"), &mut tail);
        }
        assert_eq!(tail.len(), 8);
        assert_eq!(tail.front().map(String::as_str), Some("notice 2"));
        assert_eq!(tail.back().map(String::as_str), Some("notice 9"));
    }

    #[test]
    fn battery_arguments_handle_level_status_and_invalid_internal_state() {
        assert_eq!(
            battery_action_args(&BatteryAction {
                level: Some(85),
                status: None,
            })
            .unwrap(),
            ["-battery", "85"]
        );
        assert_eq!(
            battery_action_args(&BatteryAction {
                level: None,
                status: Some(BatteryStatus::Discharging),
            })
            .unwrap(),
            ["-batteryStatus", "0"]
        );
        assert_eq!(
            battery_action_args(&BatteryAction {
                level: None,
                status: Some(BatteryStatus::Charging),
            })
            .unwrap(),
            ["-batteryStatus", "1"]
        );
        assert!(
            battery_action_args(&BatteryAction {
                level: Some(101),
                status: None,
            })
            .unwrap_err()
            .to_string()
            .contains("battery level must be between 0 and 100")
        );
        assert!(
            battery_action_args(&BatteryAction {
                level: None,
                status: None,
            })
            .unwrap_err()
            .to_string()
            .contains("battery level or status is required")
        );
    }

    #[test]
    fn geolocation_and_sensor_arguments_preserve_all_supplied_values() {
        assert_eq!(
            geolocation_action_args(&GeolocationAction {
                longitude: Some(120.5),
                latitude: Some(30.25),
                altitude: None,
                direction: Some(180.0),
            })
            .unwrap(),
            [
                "-gps",
                "-longitude",
                "120.5",
                "-latitude",
                "30.25",
                "-bearing",
                "180"
            ]
        );
        assert_eq!(
            sensor_action_args(&SensorAction {
                light_intensity: Some(1000.0),
                steps: None,
                heartrate: None,
            })
            .unwrap(),
            ["-sensor", "-light", "1000"]
        );
        assert_eq!(
            sensor_action_args(&SensorAction {
                light_intensity: None,
                steps: Some(1234),
                heartrate: None,
            })
            .unwrap(),
            ["-sensor", "-steps", "1234"]
        );
        assert_eq!(
            sensor_action_args(&SensorAction {
                light_intensity: None,
                steps: None,
                heartrate: Some(72),
            })
            .unwrap(),
            ["-sensor", "-heartrate", "72"]
        );
    }

    #[test]
    fn geolocation_arguments_reject_values_outside_the_documented_ranges() {
        for (action, field) in [
            (
                GeolocationAction {
                    longitude: Some(180.1),
                    latitude: None,
                    altitude: None,
                    direction: None,
                },
                "longitude",
            ),
            (
                GeolocationAction {
                    longitude: None,
                    latitude: Some(-90.1),
                    altitude: None,
                    direction: None,
                },
                "latitude",
            ),
            (
                GeolocationAction {
                    longitude: None,
                    latitude: None,
                    altitude: Some(10000.1),
                    direction: None,
                },
                "altitude",
            ),
            (
                GeolocationAction {
                    longitude: None,
                    latitude: None,
                    altitude: None,
                    direction: Some(360.0),
                },
                "bearing",
            ),
        ] {
            assert!(
                geolocation_action_args(&action)
                    .unwrap_err()
                    .to_string()
                    .contains(field)
            );
        }
    }

    #[test]
    fn scenes_map_to_the_emulator_direct_flags() {
        assert_eq!(
            scene_action_args(Scene::OutdoorRunning),
            ["-outdoorRunning"]
        );
        assert_eq!(
            scene_action_args(Scene::OutdoorCycling),
            ["-outdoorCycling"]
        );
        assert_eq!(
            scene_action_args(Scene::DrivingNavigation),
            ["-drivingNavigation"]
        );
    }

    #[test]
    fn sensor_arguments_reject_each_bounded_value_outside_its_range() {
        for (action, field) in [
            (
                SensorAction {
                    light_intensity: Some(100000.1),
                    steps: None,
                    heartrate: None,
                },
                "light-intensity",
            ),
            (
                SensorAction {
                    light_intensity: None,
                    steps: Some(100001),
                    heartrate: None,
                },
                "steps",
            ),
            (
                SensorAction {
                    light_intensity: None,
                    steps: None,
                    heartrate: Some(256),
                },
                "heartrate",
            ),
        ] {
            assert!(
                sensor_action_args(&action)
                    .unwrap_err()
                    .to_string()
                    .contains(field)
            );
        }
    }

    #[test]
    fn emulator_action_failures_reported_on_stdout_are_recognized() {
        assert!(emulator_action_failed(
            "Failed to obtain the command execution result of the emulator. \
             The emulator is not started or does not exist."
        ));
        assert!(emulator_action_failed("instance not exists"));
        assert!(!emulator_action_failed(""));
        assert!(!emulator_action_failed("Operation successful"));
    }

    #[test]
    fn only_a_missing_instance_makes_the_tmpdir_candidates_retry() {
        assert!(emulator_action_missing_instance(
            "Failed to obtain the command execution result of the emulator. \
             The emulator is not started or does not exist."
        ));
        assert!(!emulator_action_missing_instance(
            "Scenario simulation success."
        ));
    }

    #[cfg(unix)]
    fn fake_action_emulator(directory: &Path, body: &str, record: &Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let binary = directory.join("Emulator");
        let source = format!(
            "#!/bin/sh\nprintf '%s\\n' \"${{TMPDIR-unset}}\" >> '{}'\n{body}\n",
            record.display()
        );
        fs::write(&binary, source).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        binary
    }

    #[cfg(unix)]
    fn recorded_tmpdirs(record: &Path) -> Vec<String> {
        fs::read_to_string(record)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn action_uses_the_instance_scratch_directory_first() {
        let root = tempfile::tempdir().unwrap();
        let instance = instance_tmp_path(root.path(), "Phone A");
        fs::create_dir_all(&instance).unwrap();
        let tools = tempfile::tempdir().unwrap();
        let record = tools.path().join("record");
        let binary = fake_action_emulator(tools.path(), "exit 0", &record);

        action_owned_in(
            &context(),
            &binary,
            "Phone A",
            &["-shake".to_owned()],
            root.path(),
        )
        .unwrap();

        assert_eq!(recorded_tmpdirs(&record), [instance.display().to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn action_retries_the_existing_tmpdir_candidates_for_a_missing_instance() {
        let root = tempfile::tempdir().unwrap();
        let instance = instance_tmp_path(root.path(), "Phone A");
        fs::create_dir_all(&instance).unwrap();
        let tools = tempfile::tempdir().unwrap();
        let record = tools.path().join("record");
        let binary = fake_action_emulator(
            tools.path(),
            "printf '%s\\n' 'The emulator is not started or does not exist.' >&2\nexit 0",
            &record,
        );

        let error = action_owned_in(
            &context(),
            &binary,
            "Phone A",
            &["-shake".to_owned()],
            root.path(),
        )
        .unwrap_err();

        assert!(format!("{error:#}").contains("not started"));
        let recorded = recorded_tmpdirs(&record);
        assert_eq!(recorded.len(), 3);
        assert_eq!(recorded[0], instance.display().to_string());
        assert_eq!(recorded[1], root.path().display().to_string());
    }

    #[cfg(unix)]
    #[test]
    fn action_does_not_retry_a_non_missing_failure() {
        let root = tempfile::tempdir().unwrap();
        let instance = instance_tmp_path(root.path(), "Phone A");
        fs::create_dir_all(&instance).unwrap();
        let tools = tempfile::tempdir().unwrap();
        let record = tools.path().join("record");
        let binary = fake_action_emulator(
            tools.path(),
            "printf '%s\\n' 'permission denied' >&2\nexit 1",
            &record,
        );

        let error = action_owned_in(
            &context(),
            &binary,
            "Phone A",
            &["-shake".to_owned()],
            root.path(),
        )
        .unwrap_err();

        assert!(format!("{error:#}").contains("permission denied"));
        assert_eq!(recorded_tmpdirs(&record).len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn action_treats_a_stdout_failure_on_exit_zero_as_a_failure() {
        let root = tempfile::tempdir().unwrap();
        let instance = instance_tmp_path(root.path(), "Phone A");
        fs::create_dir_all(&instance).unwrap();
        let tools = tempfile::tempdir().unwrap();
        let record = tools.path().join("record");
        let binary = fake_action_emulator(
            tools.path(),
            "printf '%s\\n' 'Scenario simulation failed.'\nexit 0",
            &record,
        );

        let error = action_owned_in(
            &context(),
            &binary,
            "Phone A",
            &["-shake".to_owned()],
            root.path(),
        )
        .unwrap_err();

        assert!(format!("{error:#}").contains("did not run the action"));
        assert_eq!(recorded_tmpdirs(&record).len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn action_uses_the_default_tmpdir_when_no_scratch_directory_exists() {
        let root = tempfile::tempdir().unwrap();
        let missing_root = root.path().join("missing");
        let tools = tempfile::tempdir().unwrap();
        let record = tools.path().join("record");
        let binary = fake_action_emulator(tools.path(), "exit 0", &record);

        action_owned_in(
            &context(),
            &binary,
            "Phone A",
            &["-shake".to_owned()],
            &missing_root,
        )
        .unwrap();

        let recorded = recorded_tmpdirs(&record);
        assert_eq!(recorded.len(), 1);
        assert_ne!(recorded[0], missing_root.display().to_string());
    }

    #[test]
    fn numeric_validation_accepts_bounds_and_rejects_non_finite_values() {
        assert!(validate(0.0, 0.0, 1.0, "scale").is_ok());
        assert!(validate(1.0, 0.0, 1.0, "scale").is_ok());
        for value in [-0.1, 1.1, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let error = validate(value, 0.0, 1.0, "scale").unwrap_err();
            assert!(error.to_string().contains("scale must be between 0 and 1"));
        }
    }
}
