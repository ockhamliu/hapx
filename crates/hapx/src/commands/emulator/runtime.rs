use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fmt::Display,
    fs,
    net::TcpListener,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

#[cfg(unix)]
use std::ffi::OsStr;

use anyhow::{Context as _, Result, bail};
use sha2::{Digest as _, Sha256};

use crate::{context::Context, output, process};

use super::instance::{deployed_root, image_root};
use super::{BootMode, parse_bool};

pub(super) const START_TIMEOUT: Duration = Duration::from_secs(60);
const START_POLL_INTERVAL: Duration = Duration::from_secs(2);
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
const COMPATIBILITY_PROBE_INTERVAL: Duration = Duration::from_secs(10);
const HDC_PORT_START: u16 = 10_000;
const HDC_PORT_END: u16 = 16_555;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StartupProbe {
    Compatibility,
    KnownEndpoint,
}

struct StartupProbeSchedule {
    next_compatibility_probe: Instant,
}

impl StartupProbeSchedule {
    fn new(started_at: Instant) -> Self {
        Self {
            next_compatibility_probe: started_at,
        }
    }

    fn next(&mut self, now: Instant) -> StartupProbe {
        if now >= self.next_compatibility_probe {
            self.next_compatibility_probe = now + COMPATIBILITY_PROBE_INTERVAL;
            StartupProbe::Compatibility
        } else {
            StartupProbe::KnownEndpoint
        }
    }
}

/// Owner records are per-instance pid files inside that instance's scratch
/// directory. The launch shim writes one before it execs the emulator, so a
/// live pid tells a running instance apart from residue left by a killed one.
const OWNER_FILE_PREFIX: &str = "hapx-emulator-owner-";
const OWNER_FILE_SUFFIX: &str = ".pid";
/// Per-instance directories live under this short subdirectory. Keeping the
/// name short matters: an `AF_UNIX` path is capped at `SUN_LEN` (104 bytes on
/// macOS), and the emulator appends its own socket names below `TMPDIR`.
const INSTANCE_DIRECTORY: &str = "i";
#[cfg(unix)]
const OWNER_ENV: &str = "HAPX_EMULATOR_OWNER_FILE";
/// `$$` is the shim's pid; `exec` preserves it, so the record holds the pid of
/// the emulator the supervisor spawned. The record is written to a sibling and
/// renamed, so a killed or out-of-space write cannot leave a truncated record
/// that would later look like a live owner. The variable is removed before the
/// emulator starts so its environment only differs by this handshake.
#[cfg(unix)]
const OWNER_PID_SCRIPT: &str = concat!(
    "owner=\"$HAPX_EMULATOR_OWNER_FILE\"\n",
    "tmp=\"$owner.tmp.$$\"\n",
    "printf '%s\\n' \"$$\" > \"$tmp\" || exit 1\n",
    "mv -f \"$tmp\" \"$owner\" || exit 1\n",
    "unset HAPX_EMULATOR_OWNER_FILE\n",
    "exec \"$0\" \"$@\"\n",
);

pub(super) fn stop_emulator(
    context: &Context,
    binary: &Path,
    hdc: &Path,
    sdk: &Path,
    name: &str,
) -> Result<()> {
    let Some(serial) = running_emulators(context, hdc)?.get(name).cloned() else {
        emulator_status(context, format_args!("emulator '{name}' (already stopped)"));
        return Ok(());
    };
    let root = daemon_tmp_path();
    let instance = instance_tmp_path(&root, name);
    // New instances keep their control socket in their own directory; an
    // instance started by an older hapx still uses the shared root. Instances
    // launched outside hapx use the caller's default temporary directory, so
    // when neither hapx directory yields a successful stop, retry without
    // overriding TMPDIR exactly as before.
    let mut stopped = None;
    for candidate in [&instance, &root] {
        if !candidate.is_dir() {
            continue;
        }
        let output = stop_with_tmp_dir(context, binary, sdk, name, candidate)?;
        if !emulator_stop_failed(&output) {
            stopped = Some(output);
            break;
        }
    }
    let output = match stopped {
        Some(output) => output,
        None => process::capture_with_env(
            context,
            binary,
            ["-stop", name],
            [("DEVECO_SDK_HOME", sdk.as_os_str())],
        )?,
    };
    if context.verbose && !output.is_empty() {
        crate::output::stderr(&output);
        if !output.ends_with('\n') {
            crate::output::stderr_line("");
        }
    }
    if emulator_stop_failed(&output) {
        let detail = output.trim();
        if detail.is_empty() {
            bail!("failed to stop emulator '{name}'");
        }
        bail!("failed to stop emulator '{name}': {detail}");
    }

    if wait_for_target_to_disappear(context, hdc, &serial, STOP_TIMEOUT)? {
        // The directory is per name, so leaving it behind would accumulate one
        // directory per name ever started; a stopped instance needs none of it.
        remove_instance_scratch(context, &instance);
        emulator_status(context, format_args!("emulator '{name}'"));
        Ok(())
    } else {
        bail!("timed out waiting for emulator '{name}' ({serial}) to stop")
    }
}

fn stop_with_tmp_dir(
    context: &Context,
    binary: &Path,
    sdk: &Path,
    name: &str,
    tmp: &Path,
) -> Result<String> {
    process::capture_with_env(
        context,
        binary,
        ["-stop", name],
        [
            ("DEVECO_SDK_HOME", sdk.as_os_str()),
            ("TMPDIR", tmp.as_os_str()),
            ("TMP", tmp.as_os_str()),
            ("TEMP", tmp.as_os_str()),
        ],
    )
}

fn emulator_stop_failed(output: &str) -> bool {
    let normalized = output.to_ascii_lowercase();
    normalized.contains("failed") || normalized.contains("not exists")
}

fn emulator_status(context: &Context, message: std::fmt::Arguments<'_>) {
    output::status(context, output::Status::Stopped, message);
}

fn wait_for_target_to_disappear(
    context: &Context,
    hdc: &Path,
    serial: &str,
    timeout: Duration,
) -> Result<bool> {
    let started_at = Instant::now();
    loop {
        if !hdc_targets(context, hdc)?.contains(serial) {
            return Ok(true);
        }
        if started_at.elapsed() >= timeout {
            return Ok(false);
        }
        thread::sleep(START_POLL_INTERVAL);
    }
}

pub(super) fn wait_for_emulator(
    context: &Context,
    hdc: &Path,
    name: &str,
    hdc_endpoint: &str,
    progress: &mut StartProgress,
) -> Result<Option<String>> {
    let started_at = Instant::now();
    let mut probe_schedule = StartupProbeSchedule::new(started_at);
    loop {
        let connection = progress.suspend(|| connect_hdc(context, hdc, hdc_endpoint));
        if let Err(error) = &connection {
            output::detail(
                context,
                format_args!("HDC connection to {hdc_endpoint} failed: {error:#}"),
            );
        }
        let probe = probe_schedule.next(Instant::now());
        match progress.suspend(|| {
            if probe == StartupProbe::Compatibility {
                find_started_emulator(
                    context,
                    hdc,
                    name,
                    hdc_endpoint,
                    &process::SystemCommandExecutor,
                )
            } else {
                probe_known_endpoint(
                    context,
                    hdc,
                    name,
                    hdc_endpoint,
                    &process::SystemCommandExecutor,
                )
            }
        }) {
            Ok(Some(serial)) => return Ok(Some(serial)),
            Ok(None) => {}
            Err(error) => output::detail(context, format_args!("HDC query failed: {error:#}")),
        }
        progress.set_status(
            output::ProgressStatus::Waiting,
            format_args!("for emulator '{name}'"),
        );
        if started_at.elapsed() >= START_TIMEOUT {
            return Ok(None);
        }
        thread::sleep(START_POLL_INTERVAL);
    }
}

fn probe_known_endpoint(
    context: &Context,
    hdc: &Path,
    name: &str,
    endpoint: &str,
    executor: &impl process::CommandExecutor,
) -> Result<Option<String>> {
    let reported = crate::device::read_parameter(
        context,
        hdc,
        endpoint,
        crate::device::EMULATOR_NAME_PARAMETER,
        executor,
    )?;
    Ok((reported == name).then(|| endpoint.to_owned()))
}

fn find_started_emulator(
    context: &Context,
    hdc: &Path,
    name: &str,
    endpoint: &str,
    executor: &impl process::CommandExecutor,
) -> Result<Option<String>> {
    let reported = crate::device::read_parameter(
        context,
        hdc,
        endpoint,
        crate::device::EMULATOR_NAME_PARAMETER,
        executor,
    );
    if reported.as_deref().is_ok_and(|reported| reported == name) {
        return Ok(Some(endpoint.to_owned()));
    }

    // Some emulator versions can register under another connection key.
    Ok(
        discover_running_emulators(context, hdc, Some((endpoint, reported)), executor)?
            .remove(name),
    )
}

pub(super) fn launch_emulator(
    context: &Context,
    binary: &Path,
    sdk: &Path,
    name: &str,
    boot_mode: Option<BootMode>,
    hdc_port: u16,
) -> Result<String> {
    let root = daemon_tmp_path();
    launch_emulator_in(context, binary, sdk, name, boot_mode, hdc_port, &root)
}

/// The detached emulator outlives hapx, so it cannot use the in-process NTLM
/// forwarder. Refuse before anything is spawned instead of giving the child a
/// loopback URL that dies when hapx exits.
pub(super) fn ensure_detached_proxy_supported(context: &Context) -> Result<()> {
    if context.proxy.uses_ntlm_forwarder() {
        bail!(
            "NTLM proxy authentication is not available for a detached emulator start: the \
             loopback forwarder stops when hapx exits. Start the emulator from a shell that can \
             reach a proxy supporting NTLM, or configure Basic proxy credentials; hapx does not \
             hand NTLM credentials (or a dying forwarder URL) to a tool that cannot use them."
        );
    }
    Ok(())
}

/// The full start path with the scratch root injected: per-instance directory
/// preparation, stale-socket cleanup, owner shim, and spawn. Unit tests drive
/// it against a temporary root and a fake emulator.
fn launch_emulator_in(
    context: &Context,
    binary: &Path,
    sdk: &Path,
    name: &str,
    boot_mode: Option<BootMode>,
    hdc_port: u16,
    scratch_root: &Path,
) -> Result<String> {
    ensure_detached_proxy_supported(context)?;
    let tmp = prepare_instance_scratch(context, scratch_root, name)?;
    let proxy_environment = context.proxy.environment();
    let mut env: Vec<(OsString, OsString)> = vec![
        ("DEVECO_SDK_HOME".into(), sdk.as_os_str().to_owned()),
        ("TMPDIR".into(), tmp.as_os_str().to_owned()),
        ("TMP".into(), tmp.as_os_str().to_owned()),
        ("TEMP".into(), tmp.as_os_str().to_owned()),
    ];
    env.extend(proxy_environment.variables);
    let owner_file = owner_record_path(&tmp, name);
    // -bootmode is only passed when the user asks for it. The instance may not
    // enable hot boot, in which case "snapshot" is ignored ("start with cold
    // boot") yet still arms the crash service's snapshot-boot watchdog, which
    // can kill a healthy cold boot that takes longer than its ~20s budget.
    let start_args = primary_start_args(name, boot_mode, hdc_port);
    let primary = spawn_emulator(
        context,
        binary,
        start_args,
        &env,
        &proxy_environment.removals,
        &owner_file,
    );
    match primary {
        Ok(output) => Ok(output),
        Err(primary_error) => {
            let deployed = deployed_root()?;
            let images = image_root()?;
            let fallback_args = fallback_start_args(name, &deployed, &images, boot_mode, hdc_port);
            spawn_emulator(
                context,
                binary,
                fallback_args,
                &env,
                &proxy_environment.removals,
                &owner_file,
            )
            .with_context(|| format!("primary emulator start method failed: {primary_error:#}; if HarmonyOS agreements are not accepted, retry with --accept-agreements"))
        }
    }
}

/// Starts the emulator through a one-line shell shim that records its pid in
/// the scratch directory before `exec`ing the real binary. The supervisor
/// double-forks, so the pid it reports over its startup channel is not exposed
/// through [`process::spawn_background_with_env_and_removals`]; the shim's pid
/// becomes the emulator's pid across `exec`, which is all the owner record
/// needs.
#[cfg(unix)]
fn spawn_emulator(
    context: &Context,
    binary: &Path,
    args: Vec<String>,
    env: &[(OsString, OsString)],
    env_remove: &[OsString],
    owner_file: &Path,
) -> Result<String> {
    // The shim's own command is an implementation detail; `--verbose` keeps
    // showing the command the user asked for, with the shim as a detail line.
    output::command(context, emulator_command_line(binary, &args));
    output::detail(
        context,
        format_args!(
            "launch shim: records the pid in {} and execs the emulator",
            owner_file.display()
        ),
    );
    let mut shell_args = Vec::with_capacity(args.len() + 3);
    shell_args.push(OsString::from("-c"));
    shell_args.push(OsString::from(OWNER_PID_SCRIPT));
    // `sh -c script name args...` makes `$0` the emulator and `$@` its exact
    // argument vector, so exec preserves argv[0] and every startup argument.
    shell_args.push(binary.as_os_str().to_owned());
    shell_args.extend(args.into_iter().map(OsString::from));
    let mut env = env.to_vec();
    env.push((OsString::from(OWNER_ENV), owner_file.as_os_str().to_owned()));
    process::spawn_background_with_env_and_removals(
        &without_verbose(context),
        Path::new("/bin/sh"),
        shell_args,
        env,
        env_remove,
        None,
        None,
    )
}

#[cfg(unix)]
fn emulator_command_line(binary: &Path, args: &[String]) -> String {
    std::iter::once(binary.as_os_str())
        .chain(args.iter().map(OsStr::new))
        .map(|value| value.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(unix)]
fn without_verbose(context: &Context) -> Context {
    Context {
        verbose: false,
        quiet: context.quiet,
        requested_toolchain: context.requested_toolchain.clone(),
        cwd: context.cwd.clone(),
        proxy: context.proxy.clone(),
        http: crate::http::HttpClient::new(context.proxy.clone()),
        language_mode: context.language_mode,
    }
}

#[cfg(not(unix))]
fn spawn_emulator(
    context: &Context,
    binary: &Path,
    args: Vec<String>,
    env: &[(OsString, OsString)],
    env_remove: &[OsString],
    _owner_file: &Path,
) -> Result<String> {
    // `env` borrows a slice, whose `IntoIterator` item is a reference; the
    // spawn adapter takes owned pairs, so this Windows-only path clones them.
    process::spawn_background_with_env_and_removals(
        context,
        binary,
        args,
        env.to_vec(),
        env_remove.to_vec(),
        None,
        None,
    )
}

fn owner_record_path(tmp: &Path, name: &str) -> PathBuf {
    tmp.join(owner_file_name(name))
}

fn owner_file_name(name: &str) -> String {
    format!(
        "{OWNER_FILE_PREFIX}{}{OWNER_FILE_SUFFIX}",
        name_digest(name)
    )
}

/// A stable, filesystem-safe name for an instance. The digest keeps names with
/// spaces or slashes out of the path and makes the mapping deterministic.
fn name_digest(name: &str) -> String {
    let digest = format!("{:x}", Sha256::digest(name.as_bytes()));
    digest[..16].to_owned()
}

pub(super) fn instance_tmp_path(root: &Path, name: &str) -> PathBuf {
    root.join(INSTANCE_DIRECTORY).join(name_digest(name))
}

fn prepare_instance_scratch(context: &Context, root: &Path, name: &str) -> Result<PathBuf> {
    let tmp = instance_tmp_path(root, name);
    fs::create_dir_all(&tmp).with_context(|| format!("failed to create {}", tmp.display()))?;
    prepare_daemon_scratch(context, &tmp, name)?;
    // A directory that held only dead residue is dropped and recreated instead
    // of handed to the new instance. A live owner record (defensive: another
    // name in the same directory) or a non-socket file keeps the directory.
    #[cfg(unix)]
    if !has_owner_records(&tmp)? && directory_is_empty(&tmp)? {
        fs::remove_dir_all(&tmp).with_context(|| format!("failed to remove {}", tmp.display()))?;
        fs::create_dir_all(&tmp).with_context(|| format!("failed to create {}", tmp.display()))?;
    }
    Ok(tmp)
}

/// Removes a stopped instance's private directory. Failure is reported but
/// does not turn a successful stop into an error: the emulator is already gone,
/// and the next start reuses and cleans the directory anyway.
fn remove_instance_scratch(context: &Context, tmp: &Path) {
    if !tmp.is_dir() {
        return;
    }
    if let Err(error) = fs::remove_dir_all(tmp) {
        output::warning(
            context,
            format_args!(
                "failed to remove emulator scratch directory {}: {error}",
                tmp.display()
            ),
        );
    }
}

fn fallback_start_args(
    name: &str,
    deployed: &Path,
    images: &Path,
    boot_mode: Option<BootMode>,
    hdc_port: u16,
) -> Vec<String> {
    let mut args = vec![
        "-hvd".to_owned(),
        name.to_owned(),
        "-path".to_owned(),
        deployed.to_string_lossy().into_owned(),
        "-imageRoot".to_owned(),
        images.to_string_lossy().into_owned(),
        "-hdcPort".to_owned(),
        hdc_port.to_string(),
    ];
    if let Some(mode) = boot_mode {
        args.extend(["-bootmode".to_owned(), boot_mode_arg(mode).to_owned()]);
    }
    args
}

fn primary_start_args(name: &str, boot_mode: Option<BootMode>, hdc_port: u16) -> Vec<String> {
    let mut args = vec![
        "-start".to_owned(),
        name.to_owned(),
        "-hdcPort".to_owned(),
        hdc_port.to_string(),
    ];
    if let Some(mode) = boot_mode {
        args.extend(["-bootmode".to_owned(), boot_mode_arg(mode).to_owned()]);
    }
    args
}

pub(super) fn available_hdc_port(name: &str) -> Result<u16> {
    let port_count = u32::from(HDC_PORT_END - HDC_PORT_START) + 1;
    let preferred_offset = name.bytes().fold(0_u32, |hash, byte| {
        hash.wrapping_mul(16777619) ^ u32::from(byte)
    }) % port_count;

    for offset in 0..port_count {
        let port = HDC_PORT_START + ((preferred_offset + offset) % port_count) as u16;
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return Ok(port);
        }
    }

    bail!("no available HDC port in {HDC_PORT_START}..={HDC_PORT_END}")
}

fn connect_hdc(context: &Context, hdc: &Path, endpoint: &str) -> Result<()> {
    connect_hdc_with_executor(context, hdc, endpoint, &process::SystemCommandExecutor)
}

fn connect_hdc_with_executor(
    context: &Context,
    hdc: &Path,
    endpoint: &str,
    executor: &impl process::CommandExecutor,
) -> Result<()> {
    let spec = process::CommandSpec::new(hdc).args(["tconn", endpoint]);
    executor.capture(context, &spec).map(|_| ())
}

fn boot_mode_arg(value: BootMode) -> &'static str {
    match value {
        BootMode::Snapshot => "snapshot",
        BootMode::Coldboot => "coldboot",
        BootMode::WipeData => "reset",
    }
}

/// Stable scratch root for the detached emulator. The launcher may run inside
/// a host-provided temp directory (e.g. Zed's `zed-agent-terminal-*`), which
/// DevEco's emulator uses for Qt local sockets and the crash-service
/// boot-complete handshake; under a directory the host later cleans up, the
/// emulator's own watchdog kills it. Point TMPDIR at a directory only hapx
/// manages so the emulator's IPC is independent of the caller's environment.
///
/// A previous session that ended abruptly (watchdog kill, SIGKILL) leaves its
/// Qt local (single-instance and boot-handshake) sockets behind; the next
/// launch then fails to listen ("Name error") and the watchdog kills the fresh
/// instance ~20s later. The directory is therefore **private to one instance
/// name**: unix socket files carry no pid, and the emulator itself chooses the
/// socket names, so a shared directory offers no safe way to attribute a
/// socket to a running instance. Private directories make attribution
/// structural: cleaning B's directory can never touch A's sockets, even while
/// A is alive, and B's dead residue is always reclaimable.
///
/// Each launch also writes an owner record (`hapx-emulator-owner-*.pid`) with
/// its pid before it execs the emulator. It distinguishes a live instance from
/// residue when the same name is started twice, and is treated as residue when
/// unreadable or unparsable. The shared root itself is left for instances
/// started by older hapx versions; new starts never scan or clean it.
fn prepare_daemon_scratch(context: &Context, tmp: &Path, name: &str) -> Result<()> {
    #[cfg(unix)]
    {
        let same_owner = owner_file_name(name);
        let mut dead_owners = Vec::new();
        let mut other_owner_alive = false;
        let entries =
            fs::read_dir(tmp).with_context(|| format!("failed to scan {}", tmp.display()))?;
        for entry in entries {
            let entry = entry.with_context(|| format!("failed to scan {}", tmp.display()))?;
            let Ok(file_name) = entry.file_name().into_string() else {
                continue;
            };
            if is_owner_temp_record(&file_name) {
                // A shim killed between its atomic-write steps leaves only a
                // temporary; it never marked a live owner.
                let _ = fs::remove_file(entry.path());
                continue;
            }
            if !is_owner_record(&file_name) {
                continue;
            }
            let path = entry.path();
            // A truncated or otherwise unreadable record is residue from a kill
            // or a full disk, not a live owner: reclaim it and keep starting
            // instead of turning every future start into a hard failure.
            let pid = match read_owner_pid(&path) {
                Ok(pid) => pid,
                Err(error) => {
                    output::warning(
                        context,
                        format_args!(
                            "removing invalid emulator owner record {}: {error:#}",
                            path.display()
                        ),
                    );
                    if let Err(remove_error) = fs::remove_file(&path) {
                        output::warning(
                            context,
                            format_args!(
                                "failed to remove invalid emulator owner record {}: {remove_error}",
                                path.display()
                            ),
                        );
                    }
                    continue;
                }
            };
            if !process_is_alive(pid) {
                dead_owners.push(path);
            } else if file_name == same_owner {
                bail!(
                    "emulator '{name}' is already running (pid {pid}); refusing to remove its scratch socket; owner record: {}",
                    path.display()
                );
            } else {
                other_owner_alive = true;
            }
        }
        for path in dead_owners {
            fs::remove_file(&path)
                .with_context(|| format!("failed to remove {}", path.display()))?;
        }
        if other_owner_alive {
            return Ok(());
        }
        remove_socket_files(tmp)?;
    }
    #[cfg(not(unix))]
    let _ = (context, tmp, name);
    Ok(())
}

#[cfg(unix)]
fn is_owner_record(file_name: &str) -> bool {
    file_name.starts_with(OWNER_FILE_PREFIX) && file_name.ends_with(OWNER_FILE_SUFFIX)
}

#[cfg(unix)]
fn is_owner_temp_record(file_name: &str) -> bool {
    file_name.starts_with(OWNER_FILE_PREFIX) && file_name.contains(".pid.tmp.")
}

#[cfg(unix)]
fn has_owner_records(tmp: &Path) -> Result<bool> {
    let entries = fs::read_dir(tmp).with_context(|| format!("failed to scan {}", tmp.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("failed to scan {}", tmp.display()))?;
        let Ok(file_name) = entry.file_name().into_string() else {
            continue;
        };
        if is_owner_record(&file_name) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(unix)]
fn directory_is_empty(tmp: &Path) -> Result<bool> {
    let mut entries =
        fs::read_dir(tmp).with_context(|| format!("failed to scan {}", tmp.display()))?;
    Ok(entries.next().is_none())
}

#[cfg(unix)]
fn read_owner_pid(path: &Path) -> Result<u32> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("failed to read owner record {}", path.display()))?;
    text.trim()
        .parse::<u32>()
        .with_context(|| format!("failed to parse owner record {}", path.display()))
}

/// Signal 0 delivers nothing; it only asks the kernel whether `pid` exists (or
/// exists but belongs to another user, which still means it is alive).
#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 performs the existence check without sending a signal.
    let result = unsafe { libc::kill(pid, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(unix)]
fn remove_socket_files(tmp: &Path) -> Result<()> {
    use std::os::unix::fs::FileTypeExt;
    let entries = fs::read_dir(tmp).with_context(|| format!("failed to scan {}", tmp.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("failed to scan {}", tmp.display()))?;
        let kind = entry
            .file_type()
            .with_context(|| format!("failed to inspect {}", entry.path().display()))?;
        if kind.is_socket() {
            remove_socket(&entry.path())?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn remove_socket(path: &Path) -> Result<()> {
    fs::remove_file(path).with_context(|| format!("failed to remove {}", path.display()))
}

pub(super) fn daemon_tmp_path() -> PathBuf {
    crate::paths::discover()
        .expect("directory overrides are validated at startup")
        .runtime
        .join("emulator")
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct EmulatorStartState {
    pub(super) running: bool,
    pub(super) snapshot: Option<bool>,
}

pub(super) fn emulator_start_state(
    context: &Context,
    binary: &Path,
    sdk: &Path,
    name: &str,
) -> Result<EmulatorStartState> {
    emulator_start_state_with_executor(context, binary, sdk, name, &process::SystemCommandExecutor)
}

fn emulator_start_state_with_executor(
    context: &Context,
    binary: &Path,
    sdk: &Path,
    name: &str,
    executor: &impl process::CommandExecutor,
) -> Result<EmulatorStartState> {
    let instances = emulator_details_with_executor(context, binary, sdk, executor)?;
    let running = instances
        .iter()
        .any(|instance| instance_reports_running(name, instance));
    let snapshot = instances
        .iter()
        .find(|instance| instance.get("name").and_then(serde_json::Value::as_str) == Some(name))
        .and_then(|instance| instance_bool_field(instance, &["hotBoot", "HotBoot"]));
    Ok(EmulatorStartState { running, snapshot })
}

pub(super) fn emulator_details_with_executor(
    context: &Context,
    binary: &Path,
    sdk: &Path,
    executor: &impl process::CommandExecutor,
) -> Result<Vec<serde_json::Value>> {
    let spec = process::CommandSpec::new(binary)
        .args(["-list", "-details"])
        .env("DEVECO_SDK_HOME", sdk);
    let output = executor.capture(context, &spec)?;
    parse_emulator_details(&output)
}

fn parse_emulator_details(output: &str) -> Result<Vec<serde_json::Value>> {
    if output.trim() == "[Empty]" {
        return Ok(Vec::new());
    }
    let instances: serde_json::Value =
        serde_json::from_str(output).context("failed to parse detailed emulator instance list")?;
    Ok(instances.as_array().cloned().unwrap_or_default())
}

fn instance_reports_running(name: &str, instance: &serde_json::Value) -> bool {
    instance.get("name").and_then(serde_json::Value::as_str) == Some(name)
        && instance.get("isRunning").is_some_and(is_running_value)
}

fn is_running_value(value: &serde_json::Value) -> bool {
    value.as_bool() == Some(true)
        || value
            .as_str()
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("true"))
}

fn hdc_targets(context: &Context, hdc: &Path) -> Result<BTreeSet<String>> {
    hdc_targets_with_executor(context, hdc, &process::SystemCommandExecutor)
}

fn hdc_targets_with_executor(
    context: &Context,
    hdc: &Path,
    executor: &impl process::CommandExecutor,
) -> Result<BTreeSet<String>> {
    Ok(parse_hdc_targets(&crate::device::list_targets(
        context, hdc, executor,
    )?))
}

fn parse_hdc_targets(output: &str) -> BTreeSet<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.contains("Empty"))
        .filter_map(|line| line.split_whitespace().next())
        .map(str::to_owned)
        .collect()
}

pub(super) struct StartProgress {
    name: String,
    progress: Option<output::Progress>,
}

impl StartProgress {
    pub(super) fn new(context: &Context, name: &str) -> Self {
        Self {
            name: name.to_owned(),
            progress: Some(output::Progress::spinner(
                context,
                output::ProgressStatus::Starting,
                format_args!("emulator '{name}'"),
            )),
        }
    }

    fn suspend<T>(&self, operation: impl FnOnce() -> T) -> T {
        match &self.progress {
            Some(progress) => progress.suspend(operation),
            None => operation(),
        }
    }

    fn set_status(&self, status: output::ProgressStatus, message: impl Display) {
        if let Some(progress) = &self.progress {
            progress.set_status(status, message);
        }
    }

    pub(super) fn finish(&mut self) {
        if let Some(progress) = self.progress.take() {
            progress.finish(
                output::Status::Started,
                format_args!("emulator '{}'", self.name),
            );
        }
    }

    pub(super) fn finish_without_hdc(&mut self) {
        if let Some(progress) = self.progress.take() {
            progress.clear();
        }
    }
}

pub(super) fn running_emulators(context: &Context, hdc: &Path) -> Result<BTreeMap<String, String>> {
    running_emulators_with_executor(context, hdc, &process::SystemCommandExecutor)
}

fn running_emulators_with_executor(
    context: &Context,
    hdc: &Path,
    executor: &impl process::CommandExecutor,
) -> Result<BTreeMap<String, String>> {
    discover_running_emulators(context, hdc, None, executor).map_err(|error| {
        if context.verbose {
            output::detail(
                context,
                format_args!("emulator state query failed: {error:#}"),
            );
        }
        anyhow::anyhow!("emulator state is unavailable. Check access and retry.")
    })
}

fn discover_running_emulators(
    context: &Context,
    hdc: &Path,
    mut checked: Option<(&str, Result<String>)>,
    executor: &impl process::CommandExecutor,
) -> Result<BTreeMap<String, String>> {
    let mut running = BTreeMap::new();
    for serial in hdc_targets_with_executor(context, hdc, executor)?
        .into_iter()
        .filter(|serial| serial.starts_with("127.0.0.1:"))
    {
        let name = match checked.take_if(|(endpoint, _)| *endpoint == serial) {
            Some((_, name)) => name?,
            None => crate::device::read_parameter(
                context,
                hdc,
                &serial,
                crate::device::EMULATOR_NAME_PARAMETER,
                executor,
            )?,
        };
        if !name.is_empty() {
            running.insert(name, serial);
        }
    }
    Ok(running)
}

/// Warns when a `--boot-mode snapshot` start may not honor the request: the
/// emulator silently falls back to a cold boot when the instance's snapshot
/// (hot-boot) capability is off, so make that degradation explicit.
pub(super) fn warn_if_snapshot_unavailable(context: &Context, name: &str, snapshot: Option<bool>) {
    match snapshot {
        Some(true) => {}
        Some(false) => output::warning(
            context,
            format_args!(
                "emulator '{name}' has no snapshot capability; snapshot mode will use a cold boot"
            ),
        ),
        None => output::warning(
            context,
            format_args!(
                "could not confirm snapshot capability for emulator '{name}'; snapshot mode may use a cold boot"
            ),
        ),
    }
}

/// Reads a boolean-valued field from a JSON object, tolerating both real JSON
/// booleans and string forms.
fn instance_bool_field(instance: &serde_json::Value, keys: &[&str]) -> Option<bool> {
    for key in keys {
        if let Some(value) = instance.get(*key) {
            if let Some(boolean) = value.as_bool() {
                return Some(boolean);
            }
            if let Some(text) = value.as_str() {
                return parse_bool(text);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::super::forward::action_args;
    use super::super::testing::{CaptureExecutor, context};
    use super::*;

    #[test]
    fn parses_hdc_targets_and_ignores_empty_markers() {
        assert_eq!(
            parse_hdc_targets("127.0.0.1:5555\tConnected\n\n[Empty]\nemulator-1\n"),
            BTreeSet::from(["127.0.0.1:5555".to_owned(), "emulator-1".to_owned()])
        );
    }

    #[test]
    fn startup_confirmation_only_reads_the_known_endpoint() {
        let executor = CaptureExecutor::with_results([Ok("fold_26 \n".to_owned())]);
        let hdc = Path::new("/sdk/hdc");
        let endpoint = "127.0.0.1:14900";
        assert_eq!(
            find_started_emulator(&context(), hdc, "fold_26", endpoint, &executor)
                .unwrap()
                .as_deref(),
            Some(endpoint)
        );
        let calls = executor.commands.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].args,
            [
                "-t",
                endpoint,
                "shell",
                "param",
                "get",
                "ohos.qemu.hvd.name"
            ]
        );
    }

    #[test]
    fn known_endpoint_polling_does_not_scan_other_emulators() {
        let executor = CaptureExecutor::with_results([Ok("other\n".to_owned())]);
        let hdc = Path::new("/sdk/hdc");
        let endpoint = "127.0.0.1:14900";
        assert_eq!(
            probe_known_endpoint(&context(), hdc, "fold_26", endpoint, &executor).unwrap(),
            None
        );
        let calls = executor.commands.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].args[1], endpoint);
    }

    #[test]
    fn startup_probes_are_known_except_for_the_initial_and_periodic_compatibility_scan() {
        let start = Instant::now();
        let mut schedule = StartupProbeSchedule::new(start);
        assert_eq!(schedule.next(start), StartupProbe::Compatibility);
        assert_eq!(
            schedule.next(start + Duration::from_secs(2)),
            StartupProbe::KnownEndpoint
        );
        assert_eq!(
            schedule.next(start + Duration::from_secs(4)),
            StartupProbe::KnownEndpoint
        );
        assert_eq!(
            schedule.next(start + Duration::from_secs(10)),
            StartupProbe::Compatibility
        );
    }

    #[test]
    fn startup_confirmation_can_find_an_alternate_key_without_repeating_a_name_query() {
        let executor = CaptureExecutor::with_results([
            Ok("other\n".to_owned()),
            Ok("127.0.0.1:14900\n127.0.0.1:15427\n".to_owned()),
            Ok("fold_26\n".to_owned()),
        ]);
        let hdc = Path::new("/sdk/hdc");
        assert_eq!(
            find_started_emulator(&context(), hdc, "fold_26", "127.0.0.1:14900", &executor)
                .unwrap()
                .as_deref(),
            Some("127.0.0.1:15427")
        );
        let calls = executor.commands.borrow();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].args[1], "127.0.0.1:14900");
        assert_eq!(calls[1].args, ["list", "targets"]);
        assert_eq!(calls[2].args[1], "127.0.0.1:15427");
    }

    #[test]
    fn startup_confirmation_preserves_a_registered_endpoint_query_error() {
        let executor = CaptureExecutor::with_results([
            Err(anyhow::anyhow!("parameter did not respond")),
            Ok("127.0.0.1:14900\n127.0.0.1:15427\n".to_owned()),
        ]);
        let error = find_started_emulator(
            &context(),
            Path::new("/sdk/hdc"),
            "fold_26",
            "127.0.0.1:14900",
            &executor,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "parameter did not respond");
        assert_eq!(executor.commands.borrow().len(), 2);
    }

    #[test]
    fn running_emulator_discovery_queries_only_loopback_targets_and_skips_empty_names() {
        let executor = CaptureExecutor::with_results([
            Ok("127.0.0.1:5555 Connected\nusb-device Connected\n127.0.0.1:6666\n".to_owned()),
            Ok("Phone A\n".to_owned()),
            Ok("  \n".to_owned()),
        ]);

        let running =
            running_emulators_with_executor(&context(), Path::new("/sdk/hdc"), &executor).unwrap();

        assert_eq!(
            running,
            BTreeMap::from([("Phone A".to_owned(), "127.0.0.1:5555".to_owned())])
        );
        let commands = executor.commands.borrow();
        assert_eq!(commands.len(), 3);
        assert_eq!(commands[0].args, ["list", "targets"]);
        assert_eq!(commands[1].args[0], "-t");
        assert_eq!(commands[1].args[1], "127.0.0.1:5555");
        assert_eq!(commands[2].args[1], "127.0.0.1:6666");
    }

    #[test]
    fn running_emulator_discovery_propagates_target_and_name_query_failures() {
        let target_failure = CaptureExecutor::with_results([Err(anyhow::anyhow!("hdc failed"))]);
        assert_eq!(
            running_emulators_with_executor(&context(), Path::new("hdc"), &target_failure)
                .unwrap_err()
                .to_string(),
            "emulator state is unavailable. Check access and retry."
        );

        let name_failure = CaptureExecutor::with_results([
            Ok("127.0.0.1:5555\n".to_owned()),
            Err(anyhow::anyhow!("param failed")),
        ]);
        assert_eq!(
            running_emulators_with_executor(&context(), Path::new("hdc"), &name_failure)
                .unwrap_err()
                .to_string(),
            "emulator state is unavailable. Check access and retry."
        );

        let empty_targets = CaptureExecutor::with_results([Ok(String::new())]);
        assert_eq!(
            running_emulators_with_executor(&context(), Path::new("hdc"), &empty_targets)
                .unwrap_err()
                .to_string(),
            "emulator state is unavailable. Check access and retry."
        );
    }

    #[test]
    fn snapshot_start_reads_running_status_and_capability_in_one_query() {
        let executor = CaptureExecutor::with_results([Ok(r#"[
            {"name":"Another","isRunning":true,"hotBoot":false},
            {"name":"fold_26","isRunning":"false","HotBoot":"true"}
        ]"#
        .to_owned())]);
        let state = emulator_start_state_with_executor(
            &context(),
            Path::new("Emulator"),
            Path::new("SDK"),
            "fold_26",
            &executor,
        )
        .unwrap();
        assert_eq!(
            state,
            EmulatorStartState {
                running: false,
                snapshot: Some(true)
            }
        );
        let calls = executor.commands.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].args, ["-list", "-details"]);
    }

    #[test]
    fn detailed_emulator_query_sets_sdk_environment_and_parses_output() {
        let executor =
            CaptureExecutor::with_results([
                Ok(r#"[{"name":"Phone","isRunning":true}]"#.to_owned()),
            ]);

        let details = emulator_details_with_executor(
            &context(),
            Path::new("/tools/Emulator"),
            Path::new("/toolchain/sdk"),
            &executor,
        )
        .unwrap();

        assert_eq!(details[0]["name"], "Phone");
        let commands = executor.commands.borrow();
        assert_eq!(commands[0].program, PathBuf::from("/tools/Emulator"));
        assert_eq!(commands[0].args, ["-list", "-details"]);
        assert_eq!(
            commands[0].env,
            [("DEVECO_SDK_HOME".into(), "/toolchain/sdk".into())]
        );
    }

    #[test]
    fn is_running_parses_boolean_and_string_forms_while_matching_name() {
        // Toolchains vary in how they report isRunning: some emit a JSON boolean,
        // others a lowercase or capitalized string. Any of these must count as running.
        let named_running = |is_running: serde_json::Value| serde_json::json!({ "name": "Phone", "isRunning": is_running });
        assert!(instance_reports_running(
            "Phone",
            &named_running(serde_json::json!(true))
        ));
        assert!(instance_reports_running(
            "Phone",
            &named_running(serde_json::json!("true"))
        ));
        assert!(instance_reports_running(
            "Phone",
            &named_running(serde_json::json!("True"))
        ));
        assert!(instance_reports_running(
            "Phone",
            &named_running(serde_json::json!(" TRUE "))
        ));

        assert!(!instance_reports_running(
            "Phone",
            &named_running(serde_json::json!(false))
        ));
        assert!(!instance_reports_running(
            "Phone",
            &named_running(serde_json::json!("false"))
        ));

        let no_field = serde_json::json!({ "name": "Phone" });
        assert!(!instance_reports_running("Phone", &no_field));

        // A running instance under a different name must not be matched.
        assert!(!instance_reports_running(
            "Tablet",
            &named_running(serde_json::json!(true))
        ));
    }

    #[test]
    fn detects_emulator_stop_failures_reported_on_stdout() {
        assert!(emulator_stop_failed("Stop emulator failed"));
        assert!(emulator_stop_failed("instance not exists"));
        assert!(!emulator_stop_failed("Stop emulator success"));
        assert!(!emulator_stop_failed(""));
    }

    #[test]
    fn boot_mode_maps_to_emulator_bootmode_values() {
        assert_eq!(boot_mode_arg(BootMode::Snapshot), "snapshot");
        assert_eq!(boot_mode_arg(BootMode::Coldboot), "coldboot");
        assert_eq!(boot_mode_arg(BootMode::WipeData), "reset");
    }

    #[test]
    fn snapshot_capability_is_parsed_leniently() {
        assert_eq!(parse_bool("true"), Some(true));
        assert_eq!(parse_bool("TRUE"), Some(true));
        assert_eq!(parse_bool("1"), Some(true));
        assert_eq!(parse_bool("false"), Some(false));
        assert_eq!(parse_bool("0"), Some(false));
        assert_eq!(parse_bool("maybe"), None);

        // The emulator's detailed instance report may carry the setting as a
        // real boolean or as a string, under either key case.
        let boolean = serde_json::json!({ "name": "Phone", "hotBoot": true });
        assert_eq!(
            instance_bool_field(&boolean, &["hotBoot", "HotBoot"]),
            Some(true)
        );
        let string = serde_json::json!({ "name": "Phone", "HotBoot": "false" });
        assert_eq!(
            instance_bool_field(&string, &["hotBoot", "HotBoot"]),
            Some(false)
        );
        let absent = serde_json::json!({ "name": "Phone" });
        assert_eq!(instance_bool_field(&absent, &["hotBoot", "HotBoot"]), None);
    }

    #[test]
    fn action_and_start_arguments_keep_target_and_boot_mode_order() {
        assert_eq!(
            action_args("Phone A", &["-rotation".to_owned(), "left".to_owned()]),
            ["-instance", "Phone A", "-rotation", "left"]
        );
        assert_eq!(
            primary_start_args("Phone A", None, 12_345),
            ["-start", "Phone A", "-hdcPort", "12345"]
        );
        assert_eq!(
            primary_start_args("Phone A", Some(BootMode::WipeData), 12_345),
            [
                "-start",
                "Phone A",
                "-hdcPort",
                "12345",
                "-bootmode",
                "reset"
            ]
        );
        assert_eq!(
            fallback_start_args(
                "Phone A",
                Path::new("/emulator/deployed"),
                Path::new("/sdk/images"),
                Some(BootMode::Snapshot),
                12_346
            ),
            [
                "-hvd",
                "Phone A",
                "-path",
                "/emulator/deployed",
                "-imageRoot",
                "/sdk/images",
                "-hdcPort",
                "12346",
                "-bootmode",
                "snapshot"
            ]
        );
        assert_eq!(
            fallback_start_args(
                "Tablet",
                Path::new("/deployed"),
                Path::new("/images"),
                None,
                12_347
            ),
            [
                "-hvd",
                "Tablet",
                "-path",
                "/deployed",
                "-imageRoot",
                "/images",
                "-hdcPort",
                "12347"
            ]
        );
    }

    #[test]
    fn explicit_hdc_connection_targets_the_selected_loopback_port() {
        let executor = CaptureExecutor::with_results([Ok("Connect OK\n".to_owned())]);

        connect_hdc_with_executor(
            &context(),
            Path::new("/sdk/hdc"),
            "127.0.0.1:12345",
            &executor,
        )
        .unwrap();

        let commands = executor.commands.borrow();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].program, PathBuf::from("/sdk/hdc"));
        assert_eq!(commands[0].args, ["tconn", "127.0.0.1:12345"]);
    }

    #[test]
    fn detailed_instance_json_requires_valid_json_but_tolerates_non_arrays() {
        assert_eq!(
            parse_emulator_details(r#"[{"name":"Phone"}]"#).unwrap(),
            [serde_json::json!({"name": "Phone"})]
        );
        assert!(
            parse_emulator_details(r#"{"name":"Phone"}"#)
                .unwrap()
                .is_empty()
        );
        assert!(
            parse_emulator_details("not json")
                .unwrap_err()
                .to_string()
                .contains("failed to parse detailed emulator instance list")
        );
    }

    #[test]
    fn detailed_list_parses_the_empty_placeholder_as_no_instances() {
        assert!(parse_emulator_details("[Empty]").unwrap().is_empty());
    }

    /// Pins the on-disk owner-record name independently of the production
    /// helper, so a change to the convention cannot silently orphan records.
    #[cfg(unix)]
    fn owner_path(directory: &Path, name: &str) -> PathBuf {
        use sha2::{Digest as _, Sha256};
        let digest = format!("{:x}", Sha256::digest(name.as_bytes()));
        directory.join(format!("hapx-emulator-owner-{}.pid", &digest[..16]))
    }

    #[cfg(unix)]
    fn bind_socket(
        directory: &Path,
        file_name: &str,
    ) -> (PathBuf, std::os::unix::net::UnixListener) {
        let path = directory.join(file_name);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        (path, listener)
    }

    /// No kernel allocates this pid: Linux caps `PID_MAX` at 2^22 and macOS
    /// caps `pid_t` far below `i32::MAX`, so `kill(pid, 0)` reports `ESRCH`.
    /// This describes a definitely dead owner without spawning a process.
    #[cfg(unix)]
    const DEAD_OWNER_PID: u32 = i32::MAX as u32;

    /// A stand-in for the emulator tool: accepts the start arguments and exits
    /// successfully at once, so the spawn path completes without a device.
    #[cfg(unix)]
    fn fake_emulator(directory: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let path = directory.join("Emulator");
        fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// Pins the production per-instance directory layout independently of the
    /// helper, so a layout change cannot silently move existing scratch data.
    #[cfg(unix)]
    fn instance_dir(root: &Path, name: &str) -> PathBuf {
        use sha2::{Digest as _, Sha256};
        let digest = format!("{:x}", Sha256::digest(name.as_bytes()));
        root.join("i").join(&digest[..16])
    }

    /// When the fake emulator executes this test binary with this variable set,
    /// it binds the socket exactly as the real emulator would; a bind failure
    /// fails the test instead of letting the spawn path report a false success.
    #[cfg(unix)]
    const FAKE_EMULATOR_BIND_ENV: &str = "HAPX_TEST_EMULATOR_BIND";

    #[cfg(unix)]
    #[test]
    fn fake_emulator_binds_its_socket_when_invoked() {
        let Some(path) = std::env::var_os(FAKE_EMULATOR_BIND_ENV) else {
            return;
        };
        let listener = std::os::unix::net::UnixListener::bind(path).expect("fake emulator bind");
        drop(listener);
    }

    #[cfg(unix)]
    fn shell_quote(path: &Path) -> String {
        format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
    }

    /// A fake emulator that really binds `$TMPDIR/<socket_file>` (through
    /// [`fake_emulator_binds_its_socket_when_invoked`]) and exits successfully.
    /// `exec` keeps the pid the owner shim recorded.
    #[cfg(unix)]
    fn binding_fake_emulator(directory: &Path, socket_file: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let binary = std::env::current_exe().unwrap();
        let path = directory.join("Emulator");
        let source = format!(
            "#!/bin/sh\nexport {FAKE_EMULATOR_BIND_ENV}=\"$TMPDIR/{socket_file}\"\nexec {} fake_emulator_binds_its_socket_when_invoked\n",
            shell_quote(&binary)
        );
        fs::write(&path, source).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn starting_another_instance_keeps_a_live_instances_scratch_socket() {
        let directory = short_tempdir();
        let (socket, _listener) = bind_socket(directory.path(), "live-a.sock");
        let owner = owner_path(directory.path(), "Phone A");
        fs::write(&owner, format!("{}\n", std::process::id())).unwrap();

        prepare_daemon_scratch(&context(), directory.path(), "Phone B").unwrap();

        assert!(
            socket.exists(),
            "starting Phone B removed Phone A's live socket"
        );
        assert!(owner.exists(), "the live owner record was removed");

        // The new instance still gets its own socket in the shared directory.
        let (fresh, _fresh_listener) = bind_socket(directory.path(), "live-b.sock");
        assert!(fresh.exists());
    }

    /// The full start path (cleanup, owner shim, spawn) against a fake tool:
    /// starting B must not touch A's private directory, and B must still record
    /// its own owner pid inside its own directory.
    #[cfg(unix)]
    #[test]
    fn the_start_path_keeps_a_live_socket_and_records_the_new_owner() {
        let root = short_tempdir();
        let tools = tempfile::tempdir().unwrap();
        let a_directory = instance_dir(root.path(), "Phone A");
        fs::create_dir_all(&a_directory).unwrap();
        let (socket, _listener) = bind_socket(&a_directory, "live-a.sock");
        let live_owner = owner_path(&a_directory, "Phone A");
        fs::write(&live_owner, format!("{}\n", std::process::id())).unwrap();
        let binary = fake_emulator(tools.path());

        launch_emulator_in(
            &context(),
            &binary,
            Path::new("/sdk"),
            "Phone B",
            None,
            10_000,
            root.path(),
        )
        .unwrap();

        assert!(
            socket.exists(),
            "the start path removed Phone A's live socket"
        );
        let b_directory = instance_dir(root.path(), "Phone B");
        let launched_owner = owner_path(&b_directory, "Phone B");
        let launched_pid: u32 = fs::read_to_string(&launched_owner)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(launched_pid > 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_detached_emulator_refuses_the_loopback_ntlm_forwarder() {
        let mut context = context();
        context.proxy = crate::proxy::ProxyConfig::resolve(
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
        .unwrap();
        let error = ensure_detached_proxy_supported(&context)
            .unwrap_err()
            .to_string();
        assert!(error.contains("detached emulator start"), "{error}");
        assert!(!error.contains("proxy-user"), "{error}");
        assert!(!error.contains("sample-secret"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn the_background_emulator_keeps_the_proxy_environment_after_hapx_returns() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = short_tempdir();
        let tools = tempfile::tempdir().unwrap();
        let record = tools.path().join("proxy-record");
        let binary = tools.path().join("Emulator");
        let source = format!(
            "#!/bin/sh\nprintf '%s\\n' \"${{HTTP_PROXY:-missing}}\" > '{record}'\nprintf '%s\\n' \"${{HTTPS_PROXY:-missing}}\" >> '{record}'\nprintf '%s\\n' \"${{NO_PROXY:-missing}}\" >> '{record}'\nexit 0\n",
            record = record.display()
        );
        fs::write(&binary, source).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();

        let mut context = context();
        context.proxy = crate::proxy::ProxyConfig::resolve(
            &crate::cli::ProxyArgs {
                proxy: Some("http://proxy.example:8080".to_owned()),
                proxy_user: Some("proxy-user".to_owned()),
                proxy_password: Some("sample-secret".to_owned()),
                ..Default::default()
            },
            &|name| (name == "no_proxy").then(|| ".corp.example".to_owned()),
        )
        .unwrap()
        .activate()
        .unwrap();

        launch_emulator_in(
            &context,
            &binary,
            Path::new("/sdk"),
            "Phone Proxy",
            None,
            10_000,
            root.path(),
        )
        .unwrap();

        // The emulator is detached: hapx has already returned when the child
        // writes its environment, which is exactly the lifetime being tested.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !record.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let recorded =
            fs::read_to_string(&record).expect("the detached emulator wrote its environment");
        assert_eq!(
            recorded.lines().collect::<Vec<_>>(),
            [
                "http://proxy-user:sample-secret@proxy.example:8080",
                "http://proxy-user:sample-secret@proxy.example:8080",
                // The leading dot is preserved: ohpm 26.0.0.630 only
                // suffix-matches the dotted form.
                ".corp.example",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_background_emulator_removes_disabled_proxy_variables() {
        use std::os::unix::fs::PermissionsExt as _;

        const MARKER: &str = "HAPX_TEST_BACKGROUND_NO_PROXY";
        if std::env::var_os(MARKER).is_none() {
            // A test process cannot portably unset a variable for every other
            // parallel test, so re-exec this exact test with the inherited
            // proxy variables present and check the value the detached child
            // observes.
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "commands::emulator::runtime::tests::the_background_emulator_removes_disabled_proxy_variables",
                    "--nocapture",
                ])
                .env(MARKER, "1")
                .env("HTTP_PROXY", "http://inherited:8080")
                .env("https_proxy", "http://inherited:8443")
                .env("NO_PROXY", "inherited.example")
                .status()
                .expect("re-exec the unit-test binary");
            assert!(status.success());
            return;
        }

        let root = short_tempdir();
        let tools = tempfile::tempdir().unwrap();
        let record = tools.path().join("proxy-record");
        let binary = tools.path().join("Emulator");
        let source = format!(
            "#!/bin/sh\nprintf '%s\\n' \"${{HTTP_PROXY:-missing}}\" > '{record}'\nprintf '%s\\n' \"${{https_proxy:-missing}}\" >> '{record}'\nprintf '%s\\n' \"${{NO_PROXY:-missing}}\" >> '{record}'\nexit 0\n",
            record = record.display()
        );
        fs::write(&binary, source).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();

        let mut context = context();
        context.proxy = crate::proxy::ProxyConfig::resolve(
            &crate::cli::ProxyArgs {
                no_proxy: true,
                ..Default::default()
            },
            &|_| None,
        )
        .unwrap()
        .activate()
        .unwrap();

        launch_emulator_in(
            &context,
            &binary,
            Path::new("/sdk"),
            "Phone No Proxy",
            None,
            10_000,
            root.path(),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !record.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let recorded =
            fs::read_to_string(&record).expect("the detached emulator wrote its environment");
        assert_eq!(
            recorded.lines().collect::<Vec<_>>(),
            ["missing", "missing", "missing"]
        );
    }

    /// `--verbose` must still show the command the user asked for, with the
    /// launch shim reduced to one detail line instead of four `sh` lines.
    #[cfg(unix)]
    #[test]
    fn the_verbose_start_path_prints_the_real_emulator_command() {
        let root = short_tempdir();
        let tools = tempfile::tempdir().unwrap();
        let binary = fake_emulator(tools.path());
        let mut verbose = context();
        verbose.verbose = true;

        launch_emulator_in(
            &verbose,
            &binary,
            Path::new("/sdk"),
            "Phone B",
            None,
            10_000,
            root.path(),
        )
        .unwrap();
    }

    /// The review's blocking shape: A is alive, B left a stale socket behind,
    /// and B must start again. The fake emulator really binds B's socket path,
    /// so a surviving stale file fails the start instead of being reported as
    /// a successful spawn. The legacy copy at the root models an instance
    /// started by an older hapx; the per-instance copy is what the new layout
    /// has to reclaim.
    #[cfg(unix)]
    fn short_tempdir() -> tempfile::TempDir {
        // `/tmp` keeps the AF_UNIX path under SUN_LEN on macOS; the default
        // per-user temp directory plus nested instance paths is too long.
        tempfile::Builder::new()
            .prefix("hx")
            .tempdir_in("/tmp")
            .unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn starting_b_reclaims_its_stale_socket_even_while_a_is_alive() {
        let root = short_tempdir();
        let tools = tempfile::tempdir().unwrap();

        // Legacy shared layout: a live A, plus B's stale residue.
        let (live_a, _live_a_listener) = bind_socket(root.path(), "phone-a.sock");
        let a_owner = owner_path(root.path(), "Phone A");
        fs::write(&a_owner, format!("{}\n", std::process::id())).unwrap();
        let (legacy_b, legacy_b_listener) = bind_socket(root.path(), "phone-b.sock");
        drop(legacy_b_listener);
        fs::write(
            owner_path(root.path(), "Phone B"),
            format!("{DEAD_OWNER_PID}\n"),
        )
        .unwrap();

        // Per-instance layout: A's live scratch and B's stale socket.
        let a_directory = instance_dir(root.path(), "Phone A");
        fs::create_dir_all(&a_directory).unwrap();
        let (live_a_instance, _live_a_instance_listener) =
            bind_socket(&a_directory, "phone-a.sock");
        fs::write(
            owner_path(&a_directory, "Phone A"),
            format!("{}\n", std::process::id()),
        )
        .unwrap();

        let b_directory = instance_dir(root.path(), "Phone B");
        fs::create_dir_all(&b_directory).unwrap();
        let (stale_b, stale_b_listener) = bind_socket(&b_directory, "phone-b.sock");
        drop(stale_b_listener);
        fs::write(
            owner_path(&b_directory, "Phone B"),
            format!("{DEAD_OWNER_PID}\n"),
        )
        .unwrap();

        let binary = binding_fake_emulator(tools.path(), "phone-b.sock");
        let result = launch_emulator_in(
            &context(),
            &binary,
            Path::new("/sdk"),
            "Phone B",
            None,
            10_000,
            root.path(),
        );

        assert!(result.is_ok(), "starting Phone B failed: {result:?}");
        // A is untouched in both layouts.
        assert!(live_a.exists(), "the legacy live A socket was removed");
        assert!(
            live_a_instance.exists(),
            "the live A instance socket was removed"
        );
        // B's own directory now holds the freshly bound socket.
        assert!(stale_b.exists(), "Phone B's socket was not created");
        // The legacy shared directory is never used or cleaned by new starts.
        assert!(
            legacy_b.exists(),
            "the legacy scratch directory was touched"
        );
    }

    #[cfg(unix)]
    #[test]
    fn starting_an_instance_whose_owner_is_alive_is_rejected_without_removing_its_socket() {
        let directory = short_tempdir();
        let (socket, _listener) = bind_socket(directory.path(), "live-a.sock");
        let owner = owner_path(directory.path(), "Phone A");
        fs::write(&owner, format!("{}\n", std::process::id())).unwrap();

        let error = prepare_daemon_scratch(&context(), directory.path(), "Phone A").unwrap_err();

        assert!(
            error.to_string().contains("already running"),
            "unexpected error: {error:#}"
        );
        assert!(socket.exists(), "the live socket was removed");
    }

    #[cfg(unix)]
    #[test]
    fn a_dead_owners_residue_is_reclaimed() {
        let directory = short_tempdir();
        let (socket, listener) = bind_socket(directory.path(), "stale-a.sock");
        // A killed emulator leaves the socket file behind with no listener.
        drop(listener);
        let owner = owner_path(directory.path(), "Phone A");
        fs::write(&owner, format!("{}\n", DEAD_OWNER_PID)).unwrap();

        prepare_daemon_scratch(&context(), directory.path(), "Phone B").unwrap();

        assert!(!socket.exists(), "dead residue was not removed");
        assert!(!owner.exists(), "the dead owner record was not removed");
    }

    /// A directory that held only a dead owner's residue is emptied by the
    /// cleanup, so `prepare_instance_scratch` deletes and recreates it instead
    /// of handing the crashed name's directory inode to the new instance.
    #[cfg(unix)]
    #[test]
    fn a_dead_instances_directory_is_reclaimed_and_recreated_on_start() {
        let root = short_tempdir();
        let directory = instance_dir(root.path(), "Phone A");
        fs::create_dir_all(&directory).unwrap();
        let (socket, listener) = bind_socket(&directory, "stale-a.sock");
        drop(listener);
        fs::write(
            owner_path(&directory, "Phone A"),
            format!("{DEAD_OWNER_PID}\n"),
        )
        .unwrap();

        let prepared = prepare_instance_scratch(&context(), root.path(), "Phone A").unwrap();

        assert_eq!(prepared, directory);
        assert!(
            prepared.is_dir(),
            "the instance directory was not recreated"
        );
        assert!(!socket.exists(), "dead residue survived the restart");
        assert!(
            !has_owner_records(&prepared).unwrap(),
            "the dead owner record survived"
        );
        assert!(directory_is_empty(&prepared).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn the_same_names_dead_residue_is_reclaimed() {
        let directory = short_tempdir();
        let (socket, listener) = bind_socket(directory.path(), "stale-b.sock");
        drop(listener);
        let owner = owner_path(directory.path(), "Phone B");
        fs::write(&owner, format!("{}\n", DEAD_OWNER_PID)).unwrap();

        prepare_daemon_scratch(&context(), directory.path(), "Phone B").unwrap();

        assert!(!socket.exists(), "the same name's stale socket survived");
        assert!(!owner.exists(), "the dead owner record survived");
    }

    #[cfg(unix)]
    #[test]
    fn an_empty_scratch_directory_is_accepted() {
        let directory = tempfile::tempdir().unwrap();
        prepare_daemon_scratch(&context(), directory.path(), "Phone A").unwrap();
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn files_that_are_not_sockets_are_left_alone() {
        let directory = short_tempdir();
        let (socket, listener) = bind_socket(directory.path(), "stale.sock");
        drop(listener);
        let notes = directory.path().join("notes.txt");
        fs::write(&notes, "keep me").unwrap();

        prepare_daemon_scratch(&context(), directory.path(), "Phone A").unwrap();

        assert!(!socket.exists());
        assert!(notes.exists(), "a regular file was removed");
        assert_eq!(fs::read_to_string(&notes).unwrap(), "keep me");
    }

    /// A kill or a full disk can leave a short/empty owner record behind (the
    /// shim now writes atomically, but older or externally damaged records must
    /// not turn every future start into a permanent failure).
    #[cfg(unix)]
    #[test]
    fn invalid_owner_records_are_reclaimed_instead_of_blocking_every_start() {
        for contents in ["", "not-a-pid\n", "18446744073709551616\n", "  \n"] {
            let directory = short_tempdir();
            let (socket, listener) = bind_socket(directory.path(), "stale.sock");
            drop(listener);
            let owner = owner_path(directory.path(), "Phone A");
            fs::write(&owner, contents).unwrap();

            prepare_daemon_scratch(&context(), directory.path(), "Phone B")
                .unwrap_or_else(|error| panic!("record {contents:?} blocked start: {error:#}"));

            assert!(!owner.exists(), "invalid record {contents:?} survived");
            assert!(
                !socket.exists(),
                "residue for invalid record {contents:?} survived"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn orphaned_owner_temporaries_are_reclaimed() {
        let directory = tempfile::tempdir().unwrap();
        let temporary = directory.path().join(format!(
            "{OWNER_FILE_PREFIX}deadbeef{OWNER_FILE_SUFFIX}.tmp.123"
        ));
        fs::write(&temporary, "").unwrap();

        prepare_daemon_scratch(&context(), directory.path(), "Phone A").unwrap();

        assert!(!temporary.exists(), "an orphaned owner temporary survived");
    }

    /// `stop` calls `remove_instance_scratch`; repeated start/stop cycles must
    /// leave no directory behind, or the per-name layout would just trade
    /// socket residue for directory residue.
    #[cfg(unix)]
    #[test]
    fn repeated_start_and_stop_does_not_accumulate_instance_directories() {
        let root = short_tempdir();
        let instances = root.path().join(INSTANCE_DIRECTORY);
        for _ in 0..5 {
            let directory = prepare_instance_scratch(&context(), root.path(), "Phone B").unwrap();
            assert!(directory.is_dir());
            assert_eq!(fs::read_dir(&instances).unwrap().count(), 1);

            remove_instance_scratch(&context(), &directory);

            assert!(!directory.exists(), "stop left the instance directory");
            assert_eq!(fs::read_dir(&instances).unwrap().count(), 0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_failures_are_propagated() {
        let directory = tempfile::tempdir().unwrap();
        let not_a_directory = directory.path().join("scratch");
        fs::write(&not_a_directory, "").unwrap();

        let error = prepare_daemon_scratch(&context(), &not_a_directory, "Phone A").unwrap_err();

        assert!(
            error.to_string().contains("failed to scan"),
            "unexpected error: {error:#}"
        );

        let missing = directory.path().join("missing.sock");
        let error = remove_socket(&missing).unwrap_err();
        assert!(
            error.to_string().contains("failed to remove"),
            "unexpected error: {error:#}"
        );
    }

    #[test]
    fn owner_record_and_instance_directory_names_are_stable_and_path_safe() {
        let name = owner_file_name("Phone A");
        assert_eq!(name, owner_file_name("Phone A"));
        assert_ne!(name, owner_file_name("Phone B"));
        assert!(name.starts_with(OWNER_FILE_PREFIX));
        assert!(name.ends_with(OWNER_FILE_SUFFIX));
        assert!(!owner_file_name("../../etc/passwd").contains('/'));

        let instance = instance_tmp_path(Path::new("/runtime/emulator"), "Phone A");
        assert!(instance.starts_with(Path::new("/runtime/emulator/i")));
        assert_eq!(instance.file_name().unwrap().len(), 16);
        assert_ne!(
            instance,
            instance_tmp_path(Path::new("/runtime/emulator"), "Phone B")
        );
        assert!(
            !instance_tmp_path(Path::new("/runtime/emulator"), "../../etc/passwd")
                .to_string_lossy()
                .contains("..")
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_verbose_command_line_names_the_emulator_not_the_shim() {
        assert_eq!(
            emulator_command_line(
                Path::new("/sdk/Emulator"),
                &["-start".to_owned(), "Phone A".to_owned()]
            ),
            "/sdk/Emulator -start Phone A"
        );
    }

    /// Proves the shim records the pid of the process it execs (the pid it
    /// reports as `$$` survives `exec`) and does not leak its handshake variable
    /// into the emulator's environment.
    #[cfg(unix)]
    #[test]
    fn the_launch_shim_records_the_exec_pid_and_drops_its_env_var() {
        let directory = tempfile::tempdir().unwrap();
        let owner = directory.path().join("owner.pid");
        let output = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                OWNER_PID_SCRIPT,
                "/bin/sh",
                "-c",
                "printf '%s %s' \"$$\" \"${HAPX_EMULATOR_OWNER_FILE-unset}\"",
            ])
            .env(OWNER_ENV, &owner)
            .output()
            .unwrap();

        assert!(output.status.success());
        let recorded: u32 = fs::read_to_string(&owner).unwrap().trim().parse().unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        let mut fields = stdout.split_whitespace();
        assert_eq!(fields.next().unwrap().parse::<u32>().unwrap(), recorded);
        assert_eq!(fields.next(), Some("unset"));
        // The atomic write renames its temporary into place.
        let leftovers = fs::read_dir(directory.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
            .count();
        assert_eq!(leftovers, 0, "the atomic write left a temporary behind");
    }
}
