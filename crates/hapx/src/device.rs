use std::{
    collections::BTreeSet,
    net::{Ipv4Addr, SocketAddr, TcpStream},
    path::Path,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context as _, Result, bail};
use regex::Regex;
use serde::Serialize;

use crate::{context::Context, process, toolchain::ToolchainStore};

pub const EMULATOR_NAME_PARAMETER: &str = "ohos.qemu.hvd.name";
pub const NAME_PLACEHOLDER: &str = "-";
pub const PRODUCT_NAME_PARAMETER: &str = "const.product.name";
const TYPE_PARAMETER: &str = "const.product.devicetype";
const VERSION_PARAMETER: &str = "const.product.software.version";
const PARAMETER_MARKER: &str = "hapx-device-parameter:";
static REUSE_SERVER: OnceLock<AtomicBool> = OnceLock::new();
static SERVER_REUSE_PROVEN: OnceLock<AtomicBool> = OnceLock::new();

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConnectedDevice {
    pub name: String,
    pub serial: String,
    pub kind: String,
    pub device_type: String,
    pub os_version: String,
}

pub fn completion_targets() -> Vec<String> {
    let Some(cwd) = std::env::current_dir().ok() else {
        return Vec::new();
    };
    let Ok(toolchain) = ToolchainStore::open().and_then(|store| store.resolve(None, &cwd)) else {
        return Vec::new();
    };
    let hdc = toolchain.hdc();
    let context = Context {
        verbose: false,
        quiet: true,
        requested_toolchain: None,
        cwd,
        proxy: Default::default(),
        http: Default::default(),
        language_mode: None,
    };
    completion_targets_with_executor(&context, &hdc, &process::SystemCommandExecutor)
        .unwrap_or_default()
}

fn completion_targets_with_executor(
    context: &Context,
    hdc: &Path,
    executor: &impl process::CommandExecutor,
) -> Result<Vec<String>> {
    let queries = DeviceQueries {
        context,
        hdc,
        executor,
    };
    let mut values = BTreeSet::new();
    for serial in queries.serials()? {
        let name = queries.name(&serial);
        values.insert(serial);
        values.extend(name);
    }
    Ok(values.into_iter().collect())
}

pub fn target_serials(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let serial = fields.next()?;
            let status = fields.next();
            (status.is_none() || status == Some("Connected")).then_some(serial)
        })
        .filter(|serial| !serial.contains("Empty"))
        .map(str::to_owned)
        .collect()
}

pub fn is_emulator(serial: &str) -> bool {
    serial.contains("127.0.0.1") || serial.contains("emulator")
}

/// Reuse the live HDC server for read-only commands. DevEco can start it
/// with a different temporary directory, making the default client try to
/// start a second server before it connects to the existing one.
pub(crate) fn capture_hdc_query(
    context: &Context,
    spec: &process::CommandSpec,
    executor: &impl process::CommandExecutor,
) -> Result<String> {
    if !executor.supports_deadline() {
        return executor.capture(context, spec);
    }
    let reuse_server = REUSE_SERVER.get_or_init(|| {
        let port = match std::env::var("OHOS_HDC_SERVER_PORT") {
            Ok(port) => port.parse::<u16>().ok(),
            Err(_) => Some(8710),
        };
        AtomicBool::new(port.filter(|port| *port > 0).is_some_and(|port| {
            let endpoint = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
            TcpStream::connect_timeout(&endpoint, Duration::from_millis(25)).is_ok()
        }))
    });
    let proven = SERVER_REUSE_PROVEN.get_or_init(AtomicBool::default);
    capture_hdc_query_with_server(context, spec, executor, reuse_server, proven)
}

fn capture_hdc_query_with_server(
    context: &Context,
    spec: &process::CommandSpec,
    executor: &impl process::CommandExecutor,
    reuse_server: &AtomicBool,
    proven: &AtomicBool,
) -> Result<String> {
    if !reuse_server.load(Ordering::Relaxed) {
        return executor.capture(context, spec);
    }
    let mut direct = spec.clone();
    direct.args.insert(0, "-p".into());
    for index in &mut direct.redacted_arguments {
        *index += 1;
    }
    if spec.args == ["list", "targets"] {
        // A host-only query can bound discovery without interrupting device work.
        if let Ok(Some(output)) =
            executor.capture_before(context, &direct, Duration::from_millis(750))
        {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !hdc_connection_failure(&stdout)
                && !hdc_connection_failure(&stderr)
                && (!stdout.trim().is_empty() || !output.status.success())
            {
                let result = process::captured_stdout(spec, output);
                if result
                    .as_ref()
                    .is_err_and(|error| hdc_connection_failure(&error.to_string()))
                {
                    reuse_server.store(false, Ordering::Relaxed);
                    return executor.capture(context, spec);
                }
                proven.store(true, Ordering::Relaxed);
                return result;
            }
        }
    } else {
        // A slow device can still be working. Preserve its result and only
        // retry an explicit HDC client connection or option failure.
        let result = executor.capture(context, &direct);
        let connection_failed = result
            .as_ref()
            .err()
            .is_some_and(|error| hdc_connection_failure(&error.to_string()));
        if !connection_failed {
            proven.store(true, Ordering::Relaxed);
            return result;
        }
    }
    reuse_server.store(false, Ordering::Relaxed);
    proven.store(false, Ordering::Relaxed);
    executor.capture(context, spec)
}

/// Prefer the already-running server after this process has proven `-p` works.
/// The state is intentionally process-local: no endpoint or capability mapping
/// survives the command invocation.
pub(crate) fn apply_server_reuse(spec: &process::CommandSpec) -> process::CommandSpec {
    match SERVER_REUSE_PROVEN.get() {
        Some(proven) if proven.load(Ordering::Relaxed) => with_server_reuse(spec, proven),
        _ => spec.clone(),
    }
}

fn with_server_reuse(spec: &process::CommandSpec, proven: &AtomicBool) -> process::CommandSpec {
    if !proven.load(Ordering::Relaxed) {
        return spec.clone();
    }
    let mut direct = spec.clone();
    direct.args.insert(0, "-p".into());
    for index in &mut direct.redacted_arguments {
        *index += 1;
    }
    direct
}

fn hdc_connection_failure(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    [
        "connect server failed",
        "unknown operation command",
        "unknown option",
    ]
    .iter()
    .any(|failure| text.contains(failure))
}

pub(crate) fn list_targets(
    context: &Context,
    hdc: &Path,
    executor: &impl process::CommandExecutor,
) -> Result<String> {
    let output = capture_hdc_query(
        context,
        &process::CommandSpec::new(hdc).args(["list", "targets"]),
        executor,
    )?;
    if output.trim().is_empty() {
        bail!("device listing returned no output. Check access and retry.");
    }
    Ok(output)
}

pub(crate) fn read_parameter(
    context: &Context,
    hdc: &Path,
    serial: &str,
    name: &str,
    executor: &impl process::CommandExecutor,
) -> Result<String> {
    Ok(capture_hdc_query(
        context,
        &process::CommandSpec::new(hdc).args(["-t", serial, "shell", "param", "get", name]),
        executor,
    )?
    .trim()
    .to_owned())
}

pub(crate) fn connected_devices(context: &Context, hdc: &Path) -> Result<Vec<ConnectedDevice>> {
    DeviceQueries {
        context,
        hdc,
        executor: &process::SystemCommandExecutor,
    }
    .inventory()
}

pub(crate) fn connected_device(
    context: &Context,
    hdc: &Path,
    requested: Option<&str>,
) -> Result<ConnectedDevice> {
    let queries = DeviceQueries {
        context,
        hdc,
        executor: &process::SystemCommandExecutor,
    };
    queries.view(requested)
}

pub(crate) fn selected_serial(
    context: &Context,
    hdc: &Path,
    requested: Option<&str>,
) -> Result<String> {
    let queries = DeviceQueries {
        context,
        hdc,
        executor: &process::SystemCommandExecutor,
    };
    Ok(queries.select(requested)?.0)
}

struct DeviceQueries<'a, E> {
    context: &'a Context,
    hdc: &'a Path,
    executor: &'a E,
}

impl<E: process::CommandExecutor> DeviceQueries<'_, E> {
    fn serials(&self) -> Result<Vec<String>> {
        Ok(target_serials(&list_targets(
            self.context,
            self.hdc,
            self.executor,
        )?))
    }

    fn parameter(&self, serial: &str, parameter: &str) -> String {
        read_parameter(self.context, self.hdc, serial, parameter, self.executor).unwrap_or_default()
    }

    fn name(&self, serial: &str) -> Option<String> {
        let name = self.parameter(serial, name_parameter(serial));
        (!name.is_empty()).then_some(name)
    }

    fn parameters(&self, serial: &str, parameters: &[&str]) -> Vec<String> {
        let mut script = format!(
            "read_param() {{ value=$(param get \"$1\") || value=; printf '{PARAMETER_MARKER}%s\\n' \"$value\"; }}"
        );
        for parameter in parameters {
            script.push_str("; read_param ");
            script.push_str(parameter);
        }
        let spec = process::CommandSpec::new(self.hdc).args(["-t", serial, "shell", &script]);
        if let Ok(raw) = capture_hdc_query(self.context, &spec, self.executor)
            && let Some(values) = parse_parameter_batch(&raw, parameters.len())
        {
            return values;
        }
        parameters
            .iter()
            .map(|parameter| self.parameter(serial, parameter))
            .collect()
    }

    fn inventory(&self) -> Result<Vec<ConnectedDevice>> {
        Ok(self
            .serials()?
            .into_iter()
            .map(|serial| self.details(serial, None))
            .collect())
    }

    fn view(&self, requested: Option<&str>) -> Result<ConnectedDevice> {
        let (serial, name) = self.select(requested)?;
        Ok(self.details(serial, name))
    }

    fn details(&self, serial: String, name: Option<String>) -> ConnectedDevice {
        let name_key = name_parameter(&serial);
        let fields = [name_key, TYPE_PARAMETER, VERSION_PARAMETER];
        let wanted = if name.is_some() {
            &fields[1..]
        } else {
            &fields[..]
        };
        let mut values = self.parameters(&serial, wanted).into_iter();
        let name = name.unwrap_or_else(|| values.next().expect("requested the device name"));
        let device_type = values.next().expect("requested the device type");
        let os_version = normalize_os_version(&values.next().expect("requested the OS version"));
        let kind = if is_emulator(&serial) {
            "emulator"
        } else {
            "device"
        };
        ConnectedDevice {
            name: if name.is_empty() {
                NAME_PLACEHOLDER.to_owned()
            } else {
                name
            },
            kind: kind.to_owned(),
            device_type,
            os_version,
            serial,
        }
    }

    // A name may equal another device's connection key. The CLI considers both
    // matches, even when the requested string exactly equals a key.
    fn select(&self, requested: Option<&str>) -> Result<(String, Option<String>)> {
        let serials = self.serials()?;
        if let Some(requested) = requested {
            let mut selected = None;
            for serial in serials {
                let name = if serial == requested {
                    None
                } else if requested != NAME_PLACEHOLDER {
                    let name = self.name(&serial);
                    if name.as_deref() != Some(requested) {
                        continue;
                    }
                    name
                } else {
                    continue;
                };
                if selected.is_some() {
                    bail!("multiple devices named '{requested}'");
                }
                selected = Some((serial, name));
            }
            return selected.with_context(|| format!("device '{requested}' was not found"));
        }
        match serials.as_slice() {
            [] => bail!("no active devices found; start an emulator or connect a physical device"),
            [serial] => Ok((serial.clone(), None)),
            _ => bail!(
                "multiple devices connected; specify one by name or serial:\n{}",
                serials
                    .iter()
                    .map(|serial| format!(
                        "  - {} ({serial})",
                        self.name(serial).as_deref().unwrap_or(NAME_PLACEHOLDER)
                    ))
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
        }
    }
}

fn name_parameter(serial: &str) -> &'static str {
    if is_emulator(serial) {
        EMULATOR_NAME_PARAMETER
    } else {
        PRODUCT_NAME_PARAMETER
    }
}

fn parse_parameter_batch(raw: &str, expected: usize) -> Option<Vec<String>> {
    let values = raw
        .lines()
        .map(|line| {
            line.strip_prefix(PARAMETER_MARKER)
                .map(|value| value.trim().to_owned())
        })
        .collect::<Option<Vec<_>>>()?;
    (values.len() == expected).then_some(values)
}

pub(crate) fn pid_for_bundle_with_executor(
    context: &Context,
    hdc: &Path,
    serial: &str,
    bundle: &str,
    executor: &impl process::CommandExecutor,
) -> Result<String> {
    let spec = process::CommandSpec::new(hdc).args(["-t", serial, "shell", "pidof", bundle]);
    let output = capture_hdc_query(context, &spec, executor)?;
    parse_pid(&output).with_context(|| format!("no running process found for bundle '{bundle}'"))
}

pub fn normalize_os_version(value: &str) -> String {
    static VERSION: OnceLock<Regex> = OnceLock::new();
    VERSION
        .get_or_init(|| {
            Regex::new(r"\d+(?:\.\d+)+(?:\(\d+\))?").expect("OS version regex must be valid")
        })
        .find(value)
        .map_or_else(
            || value.trim().to_owned(),
            |value| value.as_str().to_owned(),
        )
}

fn parse_pid(output: &str) -> Option<String> {
    output
        .split_whitespace()
        .find(|value| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use std::{cell::RefCell, collections::VecDeque, path::PathBuf};

    #[derive(Default)]
    struct RecordingExecutor {
        specs: RefCell<Vec<process::CommandSpec>>,
        results: RefCell<VecDeque<Result<String>>>,
        bounded: RefCell<VecDeque<Option<std::process::Output>>>,
    }

    impl RecordingExecutor {
        fn with_results(results: impl IntoIterator<Item = Result<String>>) -> Self {
            Self {
                specs: RefCell::default(),
                results: RefCell::new(results.into_iter().collect()),
                bounded: RefCell::default(),
            }
        }
    }

    impl process::CommandExecutor for RecordingExecutor {
        fn run(&self, _context: &Context, _spec: &process::CommandSpec) -> Result<()> {
            unreachable!("device discovery only captures command output")
        }

        fn capture(&self, _context: &Context, spec: &process::CommandSpec) -> Result<String> {
            self.specs.borrow_mut().push(spec.clone());
            self.results
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Ok(String::new()))
        }

        fn capture_before(
            &self,
            _context: &Context,
            spec: &process::CommandSpec,
            _: Duration,
        ) -> Result<Option<std::process::Output>> {
            self.specs.borrow_mut().push(spec.clone());
            Ok(self
                .bounded
                .borrow_mut()
                .pop_front()
                .expect("unexpected bounded HDC call"))
        }

        fn replace(&self, _context: &Context, _spec: &process::CommandSpec) -> Result<()> {
            unreachable!("device discovery never replaces the current process")
        }
    }

    fn context() -> Context {
        Context {
            verbose: false,
            quiet: true,
            requested_toolchain: None,
            cwd: PathBuf::from("/project"),
            proxy: Default::default(),
            http: Default::default(),
            language_mode: None,
        }
    }

    fn queries<'a>(
        context: &'a Context,
        executor: &'a RecordingExecutor,
    ) -> DeviceQueries<'a, RecordingExecutor> {
        DeviceQueries {
            context,
            hdc: Path::new("/sdk/hdc"),
            executor,
        }
    }

    fn command_lines(executor: &RecordingExecutor) -> Vec<String> {
        executor
            .specs
            .borrow()
            .iter()
            .map(|spec| {
                spec.args
                    .iter()
                    .map(|arg| arg.to_str().unwrap())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect()
    }

    fn batch(values: &[&str]) -> String {
        values
            .iter()
            .map(|value| format!("{PARAMETER_MARKER}{value}\n"))
            .collect()
    }

    #[cfg(unix)]
    fn bounded_output(stdout: &str, stderr: &str, status: i32) -> std::process::Output {
        use std::os::unix::process::ExitStatusExt;
        std::process::Output {
            status: std::process::ExitStatus::from_raw(status << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn read_queries_only_fall_back_when_the_fast_path_is_unavailable() {
        let spec = process::CommandSpec::new("hdc").args(["list", "targets"]);
        for output in ["127.0.0.1:5555\n", "[Empty]\n"] {
            let executor = RecordingExecutor::default();
            executor
                .bounded
                .borrow_mut()
                .push_back(Some(bounded_output(output, "", 0)));
            assert_eq!(
                capture_hdc_query_with_server(
                    &context(),
                    &spec,
                    &executor,
                    &AtomicBool::new(true),
                    &AtomicBool::new(false),
                )
                .unwrap(),
                output
            );
            assert_eq!(command_lines(&executor), ["-p list targets"]);
        }
        for failure in [
            None,
            Some(bounded_output("Connect server failed\n", "", 0)),
            Some(bounded_output("Unknown operation command...\n", "", 0)),
        ] {
            let executor = RecordingExecutor::with_results([Ok("[Empty]\n".to_owned())]);
            executor.bounded.borrow_mut().push_back(failure);
            assert_eq!(
                capture_hdc_query_with_server(
                    &context(),
                    &spec,
                    &executor,
                    &AtomicBool::new(true),
                    &AtomicBool::new(false),
                )
                .unwrap(),
                "[Empty]\n"
            );
            assert_eq!(
                command_lines(&executor),
                ["-p list targets", "list targets"]
            );
        }
        let executor = RecordingExecutor::with_results([Ok("[Empty]\n".to_owned())]);
        assert_eq!(
            capture_hdc_query_with_server(
                &context(),
                &spec,
                &executor,
                &AtomicBool::new(false),
                &AtomicBool::new(false),
            )
            .unwrap(),
            "[Empty]\n"
        );
        assert_eq!(command_lines(&executor), ["list targets"]);
    }

    #[cfg(unix)]
    #[test]
    fn list_queries_retry_nonzero_old_client_and_connection_failures() {
        let spec = process::CommandSpec::new("hdc").args(["list", "targets"]);
        for failure in [
            bounded_output("", "hdc: unknown option: -p\n", 1),
            bounded_output("", "[Fail]Connect server failed\n", 1),
        ] {
            let executor = RecordingExecutor::with_results([Ok("[Empty]\n".to_owned())]);
            executor.bounded.borrow_mut().push_back(Some(failure));
            assert_eq!(
                capture_hdc_query_with_server(
                    &context(),
                    &spec,
                    &executor,
                    &AtomicBool::new(true),
                    &AtomicBool::new(false),
                )
                .unwrap(),
                "[Empty]\n"
            );
            assert_eq!(
                command_lines(&executor),
                ["-p list targets", "list targets"]
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_compatibility_fallback_disables_further_fast_probes() {
        let selection = process::CommandSpec::new("hdc").args(["list", "targets"]);
        let name = process::CommandSpec::new("hdc").args([
            "-t",
            "USB",
            "shell",
            "param",
            "get",
            PRODUCT_NAME_PARAMETER,
        ]);
        let executor =
            RecordingExecutor::with_results([Ok("USB\n".to_owned()), Ok("Phone\n".to_owned())]);
        executor.bounded.borrow_mut().push_back(None);
        let reuse_server = AtomicBool::new(true);
        let proven = AtomicBool::new(false);
        assert_eq!(
            capture_hdc_query_with_server(
                &context(),
                &selection,
                &executor,
                &reuse_server,
                &proven,
            )
            .unwrap(),
            "USB\n"
        );
        assert_eq!(
            capture_hdc_query_with_server(&context(), &name, &executor, &reuse_server, &proven,)
                .unwrap(),
            "Phone\n"
        );
        assert_eq!(
            command_lines(&executor),
            [
                "-p list targets",
                "list targets",
                "-t USB shell param get const.product.name"
            ]
        );
        assert!(!proven.load(Ordering::Relaxed));
    }

    #[test]
    fn proven_query_capability_is_the_only_enable_signal_for_followup_actions() {
        let action = process::CommandSpec::new("hdc").args([
            "-t",
            "USB",
            "shell",
            "bm",
            "install",
            "-p",
            "/tmp/app.hap",
        ]);
        assert_eq!(with_server_reuse(&action, &AtomicBool::new(false)), action);
        assert_eq!(
            with_server_reuse(&action, &AtomicBool::new(true)).args[0],
            "-p"
        );
    }

    #[cfg(unix)]
    #[test]
    fn successful_fast_query_enables_followup_server_reuse_in_the_same_process() {
        let selection = process::CommandSpec::new("hdc").args(["list", "targets"]);
        let action = process::CommandSpec::new("hdc").args(["-t", "USB", "shell", "bm", "install"]);
        let executor = RecordingExecutor::default();
        executor
            .bounded
            .borrow_mut()
            .push_back(Some(bounded_output("USB\n", "", 0)));
        let proven = AtomicBool::new(false);
        capture_hdc_query_with_server(
            &context(),
            &selection,
            &executor,
            &AtomicBool::new(true),
            &proven,
        )
        .unwrap();
        assert!(proven.load(Ordering::Relaxed));
        assert_eq!(with_server_reuse(&action, &proven).args[0], "-p");
    }

    #[test]
    fn a_device_read_waits_for_its_result_and_retries_only_connection_failures() {
        let spec = process::CommandSpec::new("hdc").args(["-t", "USB", "shell", "hidumper"]);
        for result in [
            Ok("WindowName\n".to_owned()),
            Err(anyhow!("hdc failed: dump failed")),
        ] {
            let expected = result.as_ref().cloned().map_err(ToString::to_string);
            let executor = RecordingExecutor::with_results([result]);
            assert_eq!(
                capture_hdc_query_with_server(
                    &context(),
                    &spec,
                    &executor,
                    &AtomicBool::new(true),
                    &AtomicBool::new(false),
                )
                .map_err(|error| error.to_string()),
                expected
            );
            assert_eq!(command_lines(&executor), ["-p -t USB shell hidumper"]);
        }
        let executor = RecordingExecutor::with_results([
            Err(anyhow!(
                "hdc failed with status 1: [Fail]Connect server failed"
            )),
            Ok("WindowName\n".to_owned()),
        ]);
        assert_eq!(
            capture_hdc_query_with_server(
                &context(),
                &spec,
                &executor,
                &AtomicBool::new(true),
                &AtomicBool::new(false),
            )
            .unwrap(),
            "WindowName\n"
        );
        assert_eq!(
            command_lines(&executor),
            ["-p -t USB shell hidumper", "-t USB shell hidumper"]
        );
    }

    #[test]
    fn device_reads_retry_wrapped_old_client_and_connection_failures() {
        let spec = process::CommandSpec::new("hdc").args(["-t", "USB", "shell", "hidumper"]);
        for failure in [
            "hdc failed with status 1: hdc: unknown option: -p",
            "hdc failed with status 1: [Fail]Connect server failed",
        ] {
            let executor = RecordingExecutor::with_results([
                Err(anyhow!("{failure}")),
                Ok("WindowName\n".to_owned()),
            ]);
            assert_eq!(
                capture_hdc_query_with_server(
                    &context(),
                    &spec,
                    &executor,
                    &AtomicBool::new(true),
                    &AtomicBool::new(false),
                )
                .unwrap(),
                "WindowName\n"
            );
            assert_eq!(
                command_lines(&executor),
                ["-p -t USB shell hidumper", "-t USB shell hidumper"]
            );
        }
    }

    #[test]
    fn successful_device_value_is_never_retried_for_marker_text() {
        let spec = process::CommandSpec::new("hdc").args(["-t", "USB", "shell", "hidumper"]);
        let executor = RecordingExecutor::with_results([Ok("unknown option\n".to_owned())]);
        assert_eq!(
            capture_hdc_query_with_server(
                &context(),
                &spec,
                &executor,
                &AtomicBool::new(true),
                &AtomicBool::new(false),
            )
            .unwrap(),
            "unknown option\n"
        );
        assert_eq!(command_lines(&executor), ["-p -t USB shell hidumper"]);
    }

    #[test]
    fn implicit_selection_of_a_single_device_only_lists_targets() {
        let executor = RecordingExecutor::with_results([Ok("127.0.0.1:5555\n".to_owned())]);
        assert_eq!(
            queries(&context(), &executor).select(None).unwrap().0,
            "127.0.0.1:5555"
        );
        assert_eq!(command_lines(&executor), ["list targets"]);
    }

    #[test]
    fn implicit_selection_errors_keep_names_without_reading_metadata() {
        let empty = RecordingExecutor::with_results([Ok("[Empty]\n".to_owned())]);
        assert!(
            queries(&context(), &empty)
                .select(None)
                .unwrap_err()
                .to_string()
                .contains("no active devices")
        );
        assert_eq!(command_lines(&empty), ["list targets"]);

        let multiple = RecordingExecutor::with_results([
            Ok("USB\n127.0.0.1:5555\n".to_owned()),
            Ok("Phone\n".to_owned()),
            Err(anyhow!("name unavailable")),
        ]);
        let error = queries(&context(), &multiple)
            .select(None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("Phone (USB)"));
        assert!(error.contains("- (127.0.0.1:5555)"));
        assert_eq!(
            command_lines(&multiple),
            [
                "list targets",
                "-t USB shell param get const.product.name",
                "-t 127.0.0.1:5555 shell param get ohos.qemu.hvd.name",
            ]
        );
    }

    #[test]
    fn selecting_unique_instance_reads_only_one_name_property_per_candidate() {
        let executor = RecordingExecutor::with_results([
            Ok("USB Connected\n127.0.0.1:5555\n127.0.0.1:6666 Offline\n".to_owned()),
            Ok("Phone\n".to_owned()),
            Ok("fold_26 \n".to_owned()),
        ]);
        assert_eq!(
            queries(&context(), &executor)
                .select(Some("fold_26"))
                .unwrap()
                .0,
            "127.0.0.1:5555"
        );
        assert_eq!(
            command_lines(&executor),
            [
                "list targets",
                "-t USB shell param get const.product.name",
                "-t 127.0.0.1:5555 shell param get ohos.qemu.hvd.name",
            ]
        );
    }

    #[test]
    fn serial_selection_skips_its_name_but_checks_for_alias_collisions() {
        let executor = RecordingExecutor::with_results([
            Ok("USB\n127.0.0.1:5555\nUSB2\n".to_owned()),
            Ok("USB\n".to_owned()),
        ]);
        let error = queries(&context(), &executor)
            .select(Some("USB"))
            .unwrap_err();
        assert_eq!(error.to_string(), "multiple devices named 'USB'");
        assert_eq!(
            command_lines(&executor),
            [
                "list targets",
                "-t 127.0.0.1:5555 shell param get ohos.qemu.hvd.name"
            ]
        );
        let direct = RecordingExecutor::with_results([Ok("USB\n".to_owned())]);
        assert_eq!(
            queries(&context(), &direct).select(Some("USB")).unwrap().0,
            "USB"
        );
        assert_eq!(command_lines(&direct), ["list targets"]);
    }

    #[test]
    fn repeated_alias_short_circuits_without_querying_remaining_devices() {
        let executor = RecordingExecutor::with_results([
            Ok("A\nB\nC\n".to_owned()),
            Ok("Phone\n".to_owned()),
            Ok("Phone\n".to_owned()),
        ]);
        let error = queries(&context(), &executor)
            .select(Some("Phone"))
            .unwrap_err();
        assert_eq!(error.to_string(), "multiple devices named 'Phone'");
        assert_eq!(
            command_lines(&executor),
            [
                "list targets",
                "-t A shell param get const.product.name",
                "-t B shell param get const.product.name",
            ]
        );
    }

    #[test]
    fn view_queries_details_only_for_selected_device_and_reuses_its_name() {
        let executor = RecordingExecutor::with_results([
            Ok("A\n127.0.0.1:5555\n".to_owned()),
            Ok("Phone\n".to_owned()),
            Ok("fold_26\n".to_owned()),
            Ok(batch(&["phone", "HarmonyOS 7.0.0(107)"])),
        ]);
        let view = queries(&context(), &executor)
            .view(Some("fold_26"))
            .unwrap();
        assert_eq!(view.name, "fold_26");
        assert_eq!(view.device_type, "phone");
        assert_eq!(view.os_version, "7.0.0(107)");
        let calls = command_lines(&executor);
        assert_eq!(calls.len(), 4);
        assert_eq!(
            calls[..3],
            [
                "list targets",
                "-t A shell param get const.product.name",
                "-t 127.0.0.1:5555 shell param get ohos.qemu.hvd.name"
            ]
        );
        assert!(calls[3].starts_with("-t 127.0.0.1:5555 shell "));
        assert!(calls[3].ends_with(
            "; read_param const.product.devicetype; read_param const.product.software.version"
        ));
        assert_eq!(calls[3].matches("; read_param ").count(), 2);
    }

    #[test]
    fn unmatched_name_and_failed_enumeration_never_read_details() {
        let missing = RecordingExecutor::with_results([
            Ok("USB\n".to_owned()),
            Err(anyhow!("name unavailable")),
        ]);
        assert_eq!(
            queries(&context(), &missing)
                .view(Some("missing"))
                .unwrap_err()
                .to_string(),
            "device 'missing' was not found"
        );
        assert_eq!(
            command_lines(&missing),
            ["list targets", "-t USB shell param get const.product.name"]
        );
        let failed = RecordingExecutor::with_results([Err(anyhow!("hdc unavailable"))]);
        assert_eq!(
            queries(&context(), &failed)
                .select(Some("USB"))
                .unwrap_err()
                .to_string(),
            "hdc unavailable"
        );
        assert_eq!(command_lines(&failed), ["list targets"]);
    }

    #[test]
    fn parses_the_first_numeric_application_pid() {
        assert_eq!(parse_pid("1234 5678\r\n").as_deref(), Some("1234"));
    }

    #[test]
    fn rejects_empty_or_non_numeric_pid_output() {
        assert_eq!(parse_pid(""), None);
        assert_eq!(parse_pid("com.example.demo"), None);
    }

    #[test]
    fn removes_os_names_and_alphanumeric_build_suffixes() {
        assert_eq!(
            normalize_os_version("emulator 6.0.0.130(SP7DEVC00E130R4P11)"),
            "6.0.0.130"
        );
        assert_eq!(normalize_os_version("HarmonyOS 6.0.2(22)"), "6.0.2(22)");
    }

    #[test]
    fn extracts_serials_without_hdc_connection_statuses() {
        assert_eq!(
            target_serials("127.0.0.1:5555\tConnected\nABC123\nOFFLINE\tOffline\n\n[Empty]\n"),
            ["127.0.0.1:5555", "ABC123"]
        );
    }

    #[test]
    fn discovers_physical_and_emulated_devices_with_normalized_metadata() {
        let executor = RecordingExecutor::with_results([
            Ok("ABC123\tConnected\n127.0.0.1:5555\tConnected\nOLD\tOffline\n".to_owned()),
            Ok(batch(&["Pura 90 Pro", "phone", "HarmonyOS 6.0.2(22)"])),
            Ok(batch(&[
                "emulator_dev",
                "tablet",
                "emulator 6.0.0.130(SP7DEVC00E130R4P11)",
            ])),
        ]);

        let devices = queries(&context(), &executor).inventory().unwrap();

        assert_eq!(
            devices,
            [
                ConnectedDevice {
                    name: "Pura 90 Pro".to_owned(),
                    serial: "ABC123".to_owned(),
                    kind: "device".to_owned(),
                    device_type: "phone".to_owned(),
                    os_version: "6.0.2(22)".to_owned(),
                },
                ConnectedDevice {
                    name: "emulator_dev".to_owned(),
                    serial: "127.0.0.1:5555".to_owned(),
                    kind: "emulator".to_owned(),
                    device_type: "tablet".to_owned(),
                    os_version: "6.0.0.130".to_owned(),
                },
            ]
        );
        let calls = command_lines(&executor);
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0], "list targets");
        assert!(calls[1].contains("; read_param const.product.name;"));
        assert!(calls[2].contains("; read_param ohos.qemu.hvd.name;"));
        assert!(!calls[2].contains("const.product.name"));
        for call in &calls[1..] {
            assert_eq!(call.matches("; read_param ").count(), 3);
        }
    }

    #[test]
    fn optional_metadata_failures_keep_the_device_with_empty_fields() {
        let executor = RecordingExecutor::with_results([
            Ok("ABC123\n".to_owned()),
            Ok("unframed diagnostics from legacy shell\n".to_owned()),
            Err(anyhow!("product unavailable")),
            Err(anyhow!("type unavailable")),
            Err(anyhow!("version unavailable")),
        ]);

        let devices = queries(&context(), &executor).inventory().unwrap();

        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].name, NAME_PLACEHOLDER);
        assert_eq!(devices[0].device_type, "");
        assert_eq!(devices[0].os_version, "");
        let calls = command_lines(&executor);
        assert_eq!(calls.len(), 5);
        assert_eq!(
            calls[2..],
            [
                "-t ABC123 shell param get const.product.name",
                "-t ABC123 shell param get const.product.devicetype",
                "-t ABC123 shell param get const.product.software.version"
            ]
        );
    }

    #[test]
    fn target_listing_failure_is_not_mistaken_for_an_empty_device_list() {
        let executor = RecordingExecutor::with_results([Err(anyhow!("hdc unavailable"))]);

        let error = queries(&context(), &executor).inventory().unwrap_err();

        assert_eq!(error.to_string(), "hdc unavailable");
    }

    #[test]
    fn empty_successful_target_listing_is_reported_as_a_failure() {
        let executor = RecordingExecutor::with_results([Ok(String::new())]);

        let error = queries(&context(), &executor).inventory().unwrap_err();

        assert_eq!(
            error.to_string(),
            "device listing returned no output. Check access and retry."
        );

        let executor = RecordingExecutor::with_results([Ok("[Empty]\n".to_owned())]);
        assert!(
            queries(&context(), &executor)
                .inventory()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn completion_returns_sorted_serials_and_resolved_names() {
        let executor = RecordingExecutor::with_results([
            Ok("B-SERIAL\n127.0.0.1:5555\n".to_owned()),
            Ok("Phone\n".to_owned()),
            Ok("Emulator A\n".to_owned()),
        ]);

        let values =
            completion_targets_with_executor(&context(), Path::new("/sdk/hdc"), &executor).unwrap();

        assert_eq!(
            values,
            ["127.0.0.1:5555", "B-SERIAL", "Emulator A", "Phone"]
        );
        assert_eq!(
            command_lines(&executor),
            [
                "list targets",
                "-t B-SERIAL shell param get const.product.name",
                "-t 127.0.0.1:5555 shell param get ohos.qemu.hvd.name",
            ]
        );
    }
}
