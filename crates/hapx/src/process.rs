use std::{
    ffi::{OsStr, OsString},
    io::{BufReader, Read, Seek},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

#[cfg(unix)]
use std::fs::{self, File};
#[cfg(unix)]
use std::{
    ffi::{CStr, CString},
    io::{BufRead as _, Write as _},
    os::{
        fd::{AsRawFd as _, RawFd},
        unix::{ffi::OsStrExt as _, process::ExitStatusExt as _},
    },
};

use anyhow::{Context as _, Result, bail};

use crate::{context::Context, output};

const BACKGROUND_STARTUP_GRACE: Duration = Duration::from_millis(2500);
const BACKGROUND_POLL_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct CommandSpec {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(OsString, OsString)>,
    /// Variables explicitly removed from the inherited environment.
    ///
    /// A proxy plan uses this to make a `--no-proxy` decision real: merely
    /// omitting an assignment would let an inherited `http_proxy` reach the
    /// tool. The names are applied before `env`, so a resolved assignment always
    /// wins over a removal with the same key.
    pub env_remove: Vec<OsString>,
    /// Argument indices whose value must not appear in diagnostics.
    ///
    /// The emulator takes its proxy URL as an `-http_proxy` argument, and that
    /// URL can carry Basic credentials. `--verbose` and `Debug` still name the
    /// flag but print `<redacted>` instead of the value.
    pub redacted_arguments: Vec<usize>,
    pub failure_name: Option<String>,
}

impl std::fmt::Debug for CommandSpec {
    /// Environment values are omitted: a proxy plan carries credentials in
    /// `http_proxy`/`https_proxy`, and a plan must never leak them through a
    /// debug log. Keys still identify which variables the plan sets.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CommandSpec")
            .field("program", &self.program)
            .field("args", &self.display_arguments())
            .field("cwd", &self.cwd)
            .field(
                "env",
                &self.env.iter().map(|(key, _)| key).collect::<Vec<_>>(),
            )
            .field("env_remove", &self.env_remove)
            .field("failure_name", &self.failure_name)
            .finish()
    }
}

impl CommandSpec {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            env_remove: Vec::new(),
            redacted_arguments: Vec::new(),
            failure_name: None,
        }
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn named(mut self, name: impl Into<String>) -> Self {
        self.failure_name = Some(name.into());
        self
    }

    /// Hide one argument value from `Debug` and verbose command output.
    pub fn redact_argument(mut self, index: usize) -> Self {
        assert!(
            index < self.args.len(),
            "redacted argument index {index} is outside {} arguments",
            self.args.len()
        );
        self.redacted_arguments.push(index);
        self
    }

    fn display_arguments(&self) -> Vec<String> {
        self.args
            .iter()
            .enumerate()
            .map(|(index, value)| {
                if self.redacted_arguments.contains(&index) {
                    "<redacted>".to_owned()
                } else {
                    value.to_string_lossy().into_owned()
                }
            })
            .collect()
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.args(&self.args);
        for key in &self.env_remove {
            command.env_remove(key);
        }
        command.envs(self.env.iter().map(|(key, value)| (key, value)));
        if let Some(cwd) = &self.cwd {
            command.current_dir(cwd);
        }
        command
    }

    fn display(&self) -> String {
        std::iter::once(self.program.to_string_lossy().into_owned())
            .chain(self.display_arguments())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

pub(crate) trait CommandExecutor {
    fn run(&self, context: &Context, spec: &CommandSpec) -> Result<()>;
    fn capture(&self, context: &Context, spec: &CommandSpec) -> Result<String>;
    fn supports_deadline(&self) -> bool {
        false
    }

    /// Try a command that cannot spawn a background service, then collect its
    /// output or stop it by the supplied deadline.
    fn capture_before(&self, _: &Context, _: &CommandSpec, _: Duration) -> Result<Option<Output>> {
        Ok(None)
    }
    /// Run a mechanism command whose successful output is not the caller's
    /// result.
    ///
    /// Callers use this for intermediate steps such as generating and
    /// receiving a dump file: the tool's progress lines must not reach the
    /// result stream, while a failure must still carry its diagnostics.
    /// Executors that only record or inject results fall back to
    /// [`capture`](Self::capture), which never forwards the child's output
    /// either.
    fn run_silently(&self, context: &Context, spec: &CommandSpec) -> Result<()> {
        self.capture(context, spec).map(|_| ())
    }
    /// Run a command whose output is progress rather than the caller's result.
    ///
    /// Both of the child's streams are routed to hapx's stderr, so a caller
    /// that writes a structured result to stdout (the checker's JSON, jq,
    /// short or SARIF report) keeps that stream unpolluted while installation
    /// and synchronization progress stays visible. Under `--quiet` the output
    /// is captured instead of shown, and a failure's diagnostics still reach
    /// the error. A non-zero exit is a [`CommandFailure`], which carries the
    /// tool, the status and both streams so a caller can report the failed
    /// stage without parsing prose.
    ///
    /// The default implementation keeps recording executors honest by
    /// delegating to [`run`](Self::run): a test double records exactly the
    /// command a production executor would have started.
    fn run_progress(&self, context: &Context, spec: &CommandSpec) -> Result<()> {
        self.run(context, spec)
    }
    fn replace(&self, context: &Context, spec: &CommandSpec) -> Result<()>;
}

/// A non-zero external command, with the facts a caller reports.
///
/// `run_progress` returns this instead of a formatted string so the shared
/// preparation layer can name the failed stage, the external tool and its
/// status, and tell a cancellation from an ordinary failure, without matching
/// text. The display form names the tool and the bare exit code (or the signal
/// form), so a caller can report it without parsing.
#[derive(Debug)]
pub(crate) struct CommandFailure {
    pub program: PathBuf,
    pub failure_name: Option<String>,
    pub status: ExitStatus,
    pub diagnostics: String,
}

impl CommandFailure {
    /// The logical tool name a command was planned as, or its program path.
    pub(crate) fn tool(&self) -> String {
        self.failure_name
            .clone()
            .unwrap_or_else(|| self.program.display().to_string())
    }

    /// Whether the command stopped because the caller was interrupted.
    ///
    /// A child killed by `SIGINT` reports the signal; a shell that translates
    /// it reports the conventional `128 + 2` code. Both mean "cancelled", and
    /// neither is evidence of a tool-level failure the caller should retry
    /// blindly.
    pub(crate) fn cancelled(&self) -> bool {
        if self.status.code() == Some(130) {
            return true;
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt as _;
            if self.status.signal() == Some(libc::SIGINT) {
                return true;
            }
        }
        false
    }
}

impl std::fmt::Display for CommandFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let suffix = if self.diagnostics.is_empty() {
            String::new()
        } else {
            format!(": {}", self.diagnostics)
        };
        write!(
            formatter,
            "{} failed with status {}{suffix}",
            self.tool(),
            describe_status(&self.status)
        )
    }
}

/// Render an exit status without `ExitStatus`'s own `exit status:`/`exit code:`
/// prefix, so a message that already says "status" reports `status 1` rather
/// than `status exit status: 1`. A Unix signal and a Windows crash code keep
/// their standard descriptive form because they have no decimal success code.
pub(crate) fn describe_status(status: &ExitStatus) -> String {
    let text = status.to_string();
    text.strip_prefix("exit status: ")
        .or_else(|| text.strip_prefix("exit code: "))
        .unwrap_or(&text)
        .to_owned()
}

impl std::error::Error for CommandFailure {}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SystemCommandExecutor;

impl CommandExecutor for SystemCommandExecutor {
    fn run(&self, context: &Context, spec: &CommandSpec) -> Result<()> {
        timed_external(spec, || run_spec_inner(context, spec))
    }

    fn capture(&self, context: &Context, spec: &CommandSpec) -> Result<String> {
        timed_external(spec, || capture_spec_inner(context, spec))
    }

    fn supports_deadline(&self) -> bool {
        true
    }

    fn capture_before(
        &self,
        context: &Context,
        spec: &CommandSpec,
        timeout: Duration,
    ) -> Result<Option<Output>> {
        timed_external(spec, || capture_before_inner(context, spec, timeout))
    }

    fn run_silently(&self, context: &Context, spec: &CommandSpec) -> Result<()> {
        timed_external(spec, || run_silently_inner(context, spec))
    }

    fn run_progress(&self, context: &Context, spec: &CommandSpec) -> Result<()> {
        timed_external(spec, || run_progress_inner(context, spec))
    }

    fn replace(&self, context: &Context, spec: &CommandSpec) -> Result<()> {
        timed_external(spec, || replace_spec_inner(context, spec))
    }
}

/// Run one external command as a span on the performance report's timeline.
///
/// The span records the tool's stable logical name and its wall-clock duration —
/// never its arguments, its full path or its output. With capture off
/// [`crate::perf::begin_external`] returns `None` and this is two no-op calls.
fn timed_external<T>(spec: &CommandSpec, run: impl FnOnce() -> Result<T>) -> Result<T> {
    let span = crate::perf::begin_external(spec);
    let result = run();
    crate::perf::end_external(span, result.is_ok());
    result
}

/// Start a detached program with an explicit environment delta.
///
/// A proxy plan needs both assignments and removals: `--no-proxy` is only real
/// when an inherited `http_proxy` cannot reach the detached process, and the
/// background emulator keeps running after hapx returns. Removals are applied
/// before assignments, so a resolved value always wins over a removal with the
/// same key.
pub fn spawn_background_with_env_and_removals<I, S, E, K, V, R, Q>(
    context: &Context,
    program: &Path,
    args: I,
    envs: E,
    removals: R,
    cwd: Option<&Path>,
    output_path: Option<&Path>,
) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
    E: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
    R: IntoIterator<Item = Q>,
    Q: AsRef<OsStr>,
{
    let args = args
        .into_iter()
        .map(|arg| arg.as_ref().to_owned())
        .collect::<Vec<_>>();
    let envs = envs
        .into_iter()
        .map(|(key, value)| (key.as_ref().to_owned(), value.as_ref().to_owned()))
        .collect::<Vec<_>>();
    let removals = removals
        .into_iter()
        .map(|key| key.as_ref().to_owned())
        .collect::<Vec<_>>();
    report_background_command(context, program, &args, output_path);
    spawn_background_with_grace_env_removals(
        program,
        args,
        envs,
        removals,
        cwd,
        output_path,
        BACKGROUND_STARTUP_GRACE,
    )
}

#[cfg(all(test, unix))]
fn spawn_background_with_grace<I, S>(
    context: &Context,
    program: &Path,
    args: I,
    cwd: Option<&Path>,
    output_path: &Path,
    startup_grace: Duration,
) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    spawn_background_with_grace_and_env(
        context,
        program,
        args,
        std::iter::empty::<(&str, &str)>(),
        cwd,
        Some(output_path),
        startup_grace,
    )
}

#[cfg(all(test, unix))]
fn spawn_background_with_grace_and_env<I, S, E, K, V>(
    context: &Context,
    program: &Path,
    args: I,
    envs: E,
    cwd: Option<&Path>,
    output_path: Option<&Path>,
    startup_grace: Duration,
) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
    E: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    let args = args
        .into_iter()
        .map(|arg| arg.as_ref().to_owned())
        .collect::<Vec<_>>();
    let envs = envs
        .into_iter()
        .map(|(key, value)| (key.as_ref().to_owned(), value.as_ref().to_owned()))
        .collect::<Vec<_>>();
    report_background_command(context, program, &args, output_path);
    spawn_background_with_grace_env_removals(
        program,
        args,
        envs,
        Vec::new(),
        cwd,
        output_path,
        startup_grace,
    )
}

/// Print the command a detached launch will execute, and its log destination.
fn report_background_command(
    context: &Context,
    program: &Path,
    args: &[OsString],
    output_path: Option<&Path>,
) {
    if !context.verbose {
        return;
    }
    output::command(
        context,
        format_args!(
            "{} {}",
            program.display(),
            args.iter()
                .map(|value| value.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" ")
        ),
    );
    if let Some(path) = output_path {
        output::detail(context, format_args!("output: {}", path.display()));
    }
}

fn spawn_background_with_grace_env_removals(
    program: &Path,
    args: Vec<OsString>,
    envs: Vec<(OsString, OsString)>,
    removals: Vec<OsString>,
    cwd: Option<&Path>,
    output_path: Option<&Path>,
    startup_grace: Duration,
) -> Result<String> {
    #[cfg(unix)]
    return spawn_daemonized(
        program,
        args,
        envs,
        removals,
        cwd,
        output_path,
        startup_grace,
    );

    #[cfg(not(unix))]
    {
        let _ = output_path;
        spawn_detached(program, args, envs, removals, cwd, startup_grace)
    }
}

#[cfg(unix)]
fn spawn_daemonized(
    program: &Path,
    args: Vec<std::ffi::OsString>,
    envs: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    removals: Vec<OsString>,
    cwd: Option<&Path>,
    output_path: Option<&Path>,
    startup_grace: Duration,
) -> Result<String> {
    use std::os::unix::net::UnixStream;

    if let Some(parent) = output_path.and_then(Path::parent) {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    // Discarding output is explicit: upstream may emit complete license texts.
    // No temporary log is created, even when the child exits during startup.
    let destination = output_path.unwrap_or_else(|| Path::new("/dev/null"));
    let output = File::create(destination)
        .with_context(|| format!("failed to open {}", destination.display()))?;
    let devnull = File::open("/dev/null").context("failed to open /dev/null")?;
    let (parent_control, daemon_control) =
        UnixStream::pair().context("failed to create daemon startup channel")?;
    // Arm the startup deadline before the fork. On macOS `setsockopt(SO_RCVTIMEO)`
    // starts failing with `EINVAL` on an `AF_UNIX` socket once its peer is closed,
    // and a supervised program that exits immediately can outlive its supervisor
    // before the launcher is reaped, so a later call would race with that close.
    parent_control
        .set_read_timeout(Some(startup_grace + Duration::from_secs(2)))
        .context("failed to configure daemon startup channel")?;
    // Everything the daemon needs is resolved before the fork, because a forked
    // child of a multi-threaded process must not allocate, format, or unwind.
    let working_directory = cwd
        .map(|directory| {
            CString::new(directory.as_os_str().as_bytes())
                .with_context(|| format!("invalid working directory {}", directory.display()))
        })
        .transpose()?;
    // The daemon rewrites 0, 1, and 2 and keeps `control`; every source of those
    // `dup2` calls has to sit above them or one call would overwrite a descriptor
    // a later call still reads. A CLI always owns its standard streams, so this
    // only refuses a caller that closed them instead of corrupting the daemon.
    if output.as_raw_fd() <= libc::STDERR_FILENO
        || devnull.as_raw_fd() <= libc::STDERR_FILENO
        || daemon_control.as_raw_fd() <= libc::STDERR_FILENO
    {
        bail!("refusing to daemonize without the standard streams open");
    }

    // The CLI reaches emulator launch before it starts the progress renderer or
    // any worker threads, but a unit-test binary runs one test per thread. Two
    // properties are load bearing for that case, and `daemonize2` held neither:
    //
    // * The intermediate child must leave through `_exit`. Its fork inherited
    //   the runtime mutexes of whichever threads were running, and
    //   `std::process::exit` -> `rt::cleanup` -> `drop_handler` then blocked on a
    //   `pthread_mutex` no surviving thread could unlock, so the child never
    //   exited and the launching `waitpid` never returned.
    // * Both children must drop every inherited descriptor. `fork` copies the
    //   whole table and `flock` belongs to the open file description, so a child
    //   that keeps a copy of `.index.lock` keeps the index locked after its owner
    //   released it; the next `lock_index` then blocks in `flock` instead of
    //   failing. `FD_CLOEXEC` cannot prevent that, because the supervisor never
    //   execs.
    //
    // SAFETY: `fork` only duplicates the process. The child branch calls
    // `detach_into_background_session`, which stays on async-signal-safe
    // functions until it either `_exit`s (the launcher) or returns to the
    // supervisor; nothing in the child unwinds.
    let launcher = unsafe { libc::fork() };
    if launcher < 0 {
        return Err(std::io::Error::last_os_error())
            .context("failed to fork the background launcher");
    }
    if launcher == 0 {
        // SAFETY: this is the forked child; the descriptors and the C string are
        // owned by this frame and stay valid for the whole call.
        unsafe {
            detach_into_background_session(
                output.as_raw_fd(),
                devnull.as_raw_fd(),
                daemon_control.as_raw_fd(),
                working_directory.as_deref(),
            )
        };
        // Only the supervisor continues past this point.
        let mut control = daemon_control;
        let result = supervise_background_process(
            program,
            &args,
            &envs,
            &removals,
            startup_grace,
            &mut control,
        );
        if let Err(error) = &result {
            let _ = writeln!(control, "{error:#}");
        }
        drop(control);
        // Do not unwind or flush buffers copied from the original CLI after fork.
        unsafe { libc::_exit(if result.is_ok() { 0 } else { 1 }) }
    }

    drop(daemon_control);
    drop(devnull);
    let status = wait_for_launcher(launcher)?;
    if !status.success() {
        bail!(
            "daemon launcher exited with status {}",
            describe_status(&status)
        );
    }
    let mut message = String::new();
    BufReader::new(parent_control)
        .read_line(&mut message)
        .context("failed to receive daemon startup result")?;
    let output = output_path
        .and_then(|path| output_tail(path, 16 * 1024).ok())
        .unwrap_or_default();
    let location = output_path
        .map(|path| format!("; output log: {}", path.display()))
        .unwrap_or_default();
    if message.trim() == "OK" {
        Ok(output)
    } else if message.trim().is_empty() {
        bail!(
            "daemon launcher exited without reporting startup{location}{}",
            format_output_suffix(&output)
        )
    } else {
        bail!(
            "{}{location}{}",
            message.trim(),
            format_output_suffix(&output)
        )
    }
}

/// Exit status the launcher reports when it cannot enter the daemon session.
#[cfg(unix)]
const DAEMON_LAUNCH_FAILURE: libc::c_int = 1;

/// Upper bound for the post-fork descriptor sweep.
///
/// `RLIMIT_NOFILE` is the real bound on every descriptor the CLI can hold, so the
/// sweep is exact; the clamp only keeps an unlimited limit from making it
/// unbounded. A machine that raises the limit to a million descriptors pays one
/// million `close` calls, about 0.2s, on a path that already waits seconds for
/// the background process to report startup.
#[cfg(unix)]
const MAX_SWEPT_DESCRIPTOR: libc::rlim_t = 1 << 20;

/// Detach the forked child into its own session and leave only the descriptors a
/// background supervisor is allowed to keep.
///
/// The intermediate launcher exits inside this function; the caller continues as
/// the supervisor, which owns the standard streams and the startup channel and
/// nothing else from the CLI. Every call here is async-signal-safe: a forked
/// child of a multi-threaded process can inherit a locked runtime mutex, so it
/// must not allocate, format, or run any teardown.
///
/// # Safety
///
/// Must be called in the child of a `fork`. `log`, `input`, and `control` must be
/// descriptors this frame owns, and `cwd` must outlive the call.
#[cfg(unix)]
unsafe fn detach_into_background_session(
    log: RawFd,
    input: RawFd,
    control: RawFd,
    cwd: Option<&CStr>,
) {
    // SAFETY: raw syscalls on descriptors this frame owns; every failure leaves
    // through `_exit` instead of unwinding.
    unsafe {
        if let Some(directory) = cwd
            && libc::chdir(directory.as_ptr()) != 0
        {
            libc::_exit(DAEMON_LAUNCH_FAILURE);
        }
        if libc::setsid() < 0 {
            libc::_exit(DAEMON_LAUNCH_FAILURE);
        }
        // The file creation mask `daemonize2` used, kept explicit.
        libc::umask(0o027);
        if libc::dup2(log, libc::STDOUT_FILENO) < 0
            || libc::dup2(log, libc::STDERR_FILENO) < 0
            || libc::dup2(input, libc::STDIN_FILENO) < 0
        {
            libc::_exit(DAEMON_LAUNCH_FAILURE);
        }
        close_inherited_descriptors(control);
        match libc::fork() {
            -1 => libc::_exit(DAEMON_LAUNCH_FAILURE),
            0 => {}
            _ => libc::_exit(0),
        }
    }
}

/// Close every descriptor above the standard streams except `control`.
///
/// The daemon asked for the standard streams and the startup channel; anything
/// else it inherited is a leaked resource. A lock is the dangerous case: `flock`
/// is held by the open file description, so an inherited copy keeps it held after
/// its owner dropped the guard, which turns a would-be lock conflict into a
/// silent hang in `flock`.
///
/// # Safety
///
/// Must be called in a forked child that owns nothing beyond `control`.
#[cfg(unix)]
unsafe fn close_inherited_descriptors(control: RawFd) {
    for descriptor in 3..swept_descriptor_limit() {
        if descriptor != control {
            // SAFETY: closing a descriptor the daemon did not claim is safe even
            // when it is already closed; `EBADF` needs no handling.
            unsafe { libc::close(descriptor) };
        }
    }
}

/// Highest descriptor the post-fork sweep has to consider.
#[cfg(unix)]
fn swept_descriptor_limit() -> RawFd {
    let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
    // SAFETY: `getrlimit` initializes its out parameter when it succeeds, and the
    // failure branch reads nothing from it.
    let current = unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) == 0 {
            limit.assume_init().rlim_cur
        } else {
            libc::RLIM_INFINITY
        }
    };
    current.min(MAX_SWEPT_DESCRIPTOR) as RawFd
}

/// Reap the launcher, retrying the interruptions a loaded machine sends.
#[cfg(unix)]
fn wait_for_launcher(launcher: libc::pid_t) -> Result<ExitStatus> {
    let mut status = 0;
    loop {
        // SAFETY: `launcher` is the pid this process just forked, and `status` is
        // a valid out parameter for the duration of the call.
        let waited = unsafe { libc::waitpid(launcher, &mut status, 0) };
        if waited == launcher {
            return Ok(ExitStatus::from_raw(status));
        }
        if waited < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error).context("failed to wait for the daemon launcher");
        }
    }
}

#[cfg(unix)]
fn supervise_background_process(
    program: &Path,
    args: &[std::ffi::OsString],
    envs: &[(std::ffi::OsString, std::ffi::OsString)],
    removals: &[OsString],
    startup_grace: Duration,
    control: &mut std::os::unix::net::UnixStream,
) -> Result<()> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    apply_background_environment(&mut command, envs, removals);
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to execute {}", program.display()))?;
    let started_at = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            if status.success() {
                writeln!(control, "OK").context("failed to report daemon startup")?;
                return Ok(());
            }
            bail!(
                "background process exited with status {}",
                describe_status(&status)
            );
        }
        if started_at.elapsed() >= startup_grace {
            break;
        }
        thread::sleep(BACKGROUND_POLL_INTERVAL);
    }

    writeln!(control, "OK").context("failed to report daemon startup")?;
    let status = child.wait()?;
    if status.success() {
        Ok(())
    } else {
        output::error(format_args!(
            "background process exited with status {}",
            describe_status(&status)
        ));
        bail!(
            "background process exited with status {}",
            describe_status(&status)
        )
    }
}

#[cfg(unix)]
fn format_output_suffix(output: &str) -> String {
    if output.is_empty() {
        String::new()
    } else {
        format!("\n{output}")
    }
}

#[cfg(unix)]
fn output_tail(path: &Path, max_bytes: usize) -> Result<String> {
    let output = fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    let start = output.len().saturating_sub(max_bytes);
    Ok(String::from_utf8_lossy(&output[start..]).trim().to_owned())
}

/// Apply a background plan's removals first, then its assignments.
///
/// This is the same precedence `CommandSpec` uses for foreground tools: a
/// resolved value wins over a removal of the same key, while every other
/// removal keeps an inherited variable away from the detached child.
fn apply_background_environment(
    command: &mut Command,
    envs: &[(OsString, OsString)],
    removals: &[OsString],
) {
    for key in removals {
        command.env_remove(key);
    }
    command.envs(envs.iter().map(|(key, value)| (key, value)));
}

#[cfg(not(unix))]
fn spawn_detached(
    program: &Path,
    args: Vec<std::ffi::OsString>,
    envs: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    removals: Vec<OsString>,
    cwd: Option<&Path>,
    startup_grace: Duration,
) -> Result<String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    apply_background_environment(&mut command, &envs, &removals);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to execute {}", program.display()))?;
    monitor_background_startup(&mut child, startup_grace)
}

#[cfg(not(unix))]
fn monitor_background_startup(
    child: &mut std::process::Child,
    startup_grace: Duration,
) -> Result<String> {
    let started_at = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return ensure_background_startup_status(status, Vec::new());
        }
        if started_at.elapsed() >= startup_grace {
            return Ok(String::new());
        }
        thread::sleep(BACKGROUND_POLL_INTERVAL);
    }
}

#[cfg(not(unix))]
fn ensure_background_startup_status(status: ExitStatus, output: Vec<u8>) -> Result<String> {
    let output = String::from_utf8_lossy(&output).trim().to_owned();
    if status.success() {
        return Ok(output);
    }
    if output.is_empty() {
        bail!(
            "background process exited with status {}",
            describe_status(&status)
        )
    } else {
        bail!(
            "background process exited with status {}\n{output}",
            describe_status(&status)
        )
    }
}

pub(crate) fn run_spec(context: &Context, spec: &CommandSpec) -> Result<()> {
    SystemCommandExecutor.run(context, spec)
}

/// How a streamed command's standard input is wired.
#[derive(Clone, Copy, Debug)]
pub(crate) enum StreamedStdin {
    /// Keep the parent's stdin so an interactive prompt remains usable.
    Inherit,
    /// Wire stdin to the null device so the tool reads EOF immediately instead
    /// of blocking on input its caller never sends.
    Null,
}

impl StreamedStdin {
    fn stdio(self) -> Stdio {
        match self {
            Self::Inherit => Stdio::inherit(),
            Self::Null => Stdio::null(),
        }
    }
}

/// The finished result of a streamed command.
///
/// Callers inspect the exit status and the captured stderr themselves, because
/// tools such as the emulator report failures on stderr while exiting 0 and a
/// caller may need to recognize tool-specific output before it is turned into a
/// generic failure.
pub(crate) struct StreamedOutcome {
    pub(crate) status: ExitStatus,
    pub(crate) stderr: String,
}

impl StreamedOutcome {
    /// Whether the command exited successfully.
    pub(crate) fn succeeded(&self) -> bool {
        self.status.success()
    }

    /// Present the outcome the way [`run_streaming_spec`] reports it: the captured
    /// stderr on a clean exit, a failure carrying the exit status otherwise.
    pub(crate) fn into_result(self, program: &Path, failure_name: Option<&str>) -> Result<String> {
        if self.status.success() {
            return Ok(self.stderr);
        }
        let suffix = if self.stderr.is_empty() {
            String::new()
        } else {
            format!(": {}", self.stderr)
        };
        match failure_name {
            Some(name) => bail!(
                "{name} failed with status {}{suffix}",
                describe_status(&self.status)
            ),
            None => bail!(
                "{} failed with status {}{suffix}",
                program.display(),
                describe_status(&self.status)
            ),
        }
    }
}

/// Run a command from a fully resolved spec and forward stdout chunks to
/// `on_stdout` as they arrive, keeping stdin inherited so interactive prompts
/// remain usable. Returns the captured stderr so the caller can decide whether
/// it indicates failure: some emulator versions report download errors on
/// stderr while exiting 0. The spec carries the environment the plan selected,
/// so a streamed command observes exactly the toolchain the caller resolved.
pub(crate) fn run_streaming_spec<F>(
    context: &Context,
    spec: &CommandSpec,
    on_stdout: F,
) -> Result<String>
where
    F: FnMut(&[u8]),
{
    let mut on_stdout = on_stdout;
    stream_spec_inner(context, spec, StreamedStdin::Inherit, &mut on_stdout)?
        .into_result(&spec.program, spec.failure_name.as_deref())
}

/// Stream a command from a fully resolved spec with an explicit stdin wiring
/// and hand back its exit status and captured stderr, so the caller can
/// classify tool-specific output before a generic error is assembled.
pub(crate) fn stream_with_stdin_spec<F>(
    context: &Context,
    spec: &CommandSpec,
    stdin: StreamedStdin,
    on_stdout: F,
) -> Result<StreamedOutcome>
where
    F: FnMut(&[u8]),
{
    let mut on_stdout = on_stdout;
    stream_spec_inner(context, spec, stdin, &mut on_stdout)
}

fn stream_spec_inner(
    context: &Context,
    spec: &CommandSpec,
    stdin: StreamedStdin,
    on_stdout: &mut dyn FnMut(&[u8]),
) -> Result<StreamedOutcome> {
    output::command(context, spec.display());
    let mut child = spec
        .command()
        .stdin(stdin.stdio())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to execute {}", spec.program.display()))?;
    let stderr = child.stderr.take().expect("stderr is piped");
    let stderr_thread = thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = BufReader::new(stderr).read_to_end(&mut buffer);
        buffer
    });
    if let Some(stdout) = child.stdout.as_mut() {
        let mut buffer = [0u8; 8192];
        loop {
            let read = stdout
                .read(&mut buffer)
                .with_context(|| format!("failed to read {}", spec.program.display()))?;
            if read == 0 {
                break;
            }
            on_stdout(&buffer[..read]);
        }
    }
    let status = child
        .wait()
        .with_context(|| format!("failed to wait for {}", spec.program.display()))?;
    let stderr = String::from_utf8_lossy(&stderr_thread.join().expect("stderr reader panicked"))
        .trim()
        .to_owned();
    Ok(StreamedOutcome { status, stderr })
}

fn run_spec_inner(context: &Context, spec: &CommandSpec) -> Result<()> {
    output::command(context, spec.display());
    if context.quiet {
        let output = spec
            .command()
            .output()
            .with_context(|| format!("failed to execute {}", spec.program.display()))?;
        if output.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            let suffix = if stderr.is_empty() {
                String::new()
            } else {
                format!(": {stderr}")
            };
            if let Some(name) = &spec.failure_name {
                bail!(
                    "{name} failed with status {}{suffix}",
                    describe_status(&output.status)
                )
            } else {
                bail!(
                    "{} exited with status {}{suffix}",
                    spec.program.display(),
                    describe_status(&output.status)
                )
            }
        }
    } else {
        let status = spec
            .command()
            .status()
            .with_context(|| format!("failed to execute {}", spec.program.display()))?;
        if let Some(name) = &spec.failure_name
            && !status.success()
        {
            bail!("{name} failed with status {}", describe_status(&status))
        }
        ensure_success(status, &spec.program)
    }
}

/// Run a mechanism command without letting its successful output reach the
/// caller's result stream.
///
/// Tools such as `hdc` print progress lines (`DumpLayout saved to:`,
/// `FileTransfer finish, ...`) on stdout. Inheriting that stream interleaves
/// those lines with a command's machine-readable result, so both streams are
/// captured instead: a success drops them, and a failure keeps them in the
/// error. `--verbose` forwards the captured streams to stderr, where
/// diagnostics belong, leaving the result stream untouched.
fn run_silently_inner(context: &Context, spec: &CommandSpec) -> Result<()> {
    output::command(context, spec.display());
    let output = spec
        .command()
        .output()
        .with_context(|| format!("failed to execute {}", spec.program.display()))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if context.verbose {
        forward_to_stderr(&stdout);
        forward_to_stderr(&stderr);
    }
    if output.status.success() {
        return Ok(());
    }
    let diagnostics = [stdout.trim(), stderr.trim()]
        .into_iter()
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let suffix = if diagnostics.is_empty() {
        String::new()
    } else {
        format!(": {diagnostics}")
    };
    if let Some(name) = &spec.failure_name {
        bail!(
            "{name} failed with status {}{suffix}",
            describe_status(&output.status)
        )
    } else {
        bail!(
            "{} exited with status {}{suffix}",
            spec.program.display(),
            describe_status(&output.status)
        )
    }
}

/// Write a captured stream to stderr, terminating the line when the tool did
/// not.
fn forward_to_stderr(output: &str) {
    if output.is_empty() {
        return;
    }
    output::stderr(output);
    if !output.ends_with('\n') {
        output::stderr_line("");
    }
}

/// Run a command whose output is progress and route both streams to stderr.
///
/// The child's stdout is forwarded live so a long installation shows its
/// progress; stderr is collected on its own thread (two pipes must not be read
/// in sequence, or a full one blocks the other) and forwarded when the command
/// finishes, which is where a tool's error detail lives. Under `--quiet` the
/// output is captured instead: nothing is shown on success, and a failure
/// keeps both streams in its [`CommandFailure`] diagnostics.
fn run_progress_inner(context: &Context, spec: &CommandSpec) -> Result<()> {
    output::command(context, spec.display());
    let mut child = spec
        .command()
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to execute {}", spec.program.display()))?;
    let stderr = child.stderr.take().expect("stderr is piped");
    let stderr_thread = thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = BufReader::new(stderr).read_to_end(&mut buffer);
        buffer
    });
    let mut captured = Vec::new();
    if let Some(stdout) = child.stdout.as_mut() {
        let mut buffer = [0u8; 8192];
        loop {
            let read = stdout
                .read(&mut buffer)
                .with_context(|| format!("failed to read {}", spec.program.display()))?;
            if read == 0 {
                break;
            }
            if context.quiet {
                captured.extend_from_slice(&buffer[..read]);
            }
            if !context.quiet {
                output::stderr(String::from_utf8_lossy(&buffer[..read]));
            }
        }
    }
    let status = child
        .wait()
        .with_context(|| format!("failed to wait for {}", spec.program.display()))?;
    let stderr = String::from_utf8_lossy(&stderr_thread.join().expect("stderr reader panicked"))
        .trim()
        .to_owned();
    if !context.quiet {
        forward_to_stderr(&stderr);
    }
    if status.success() {
        return Ok(());
    }
    let stdout = String::from_utf8_lossy(&captured);
    let diagnostics = [stdout.trim(), stderr.trim()]
        .into_iter()
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    Err(CommandFailure {
        program: spec.program.clone(),
        failure_name: spec.failure_name.clone(),
        status,
        diagnostics,
    }
    .into())
}

pub fn capture_with_env<I, S, E, K, V>(
    context: &Context,
    program: &Path,
    args: I,
    envs: E,
) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
    E: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    let mut spec =
        CommandSpec::new(program).args(args.into_iter().map(|arg| arg.as_ref().to_owned()));
    // This helper is the generic capture path (emulator list/stop probes): it
    // still receives the one proxy plan, which is also what strips hapx's own
    // HAPX_* inputs from the child environment.
    context.proxy.apply_to(&mut spec);
    for (key, value) in envs {
        spec = spec.env(key.as_ref(), value.as_ref());
    }
    capture_spec(context, &spec)
}

pub(crate) fn capture_spec(context: &Context, spec: &CommandSpec) -> Result<String> {
    SystemCommandExecutor.capture(context, spec)
}

fn capture_before_inner(
    context: &Context,
    spec: &CommandSpec,
    timeout: Duration,
) -> Result<Option<Output>> {
    // Files keep the subprocess from blocking on a full pipe while we watch its deadline.
    let mut stdout = tempfile::tempfile()?;
    let mut stderr = tempfile::tempfile()?;
    output::command(context, spec.display());
    let mut child = spec
        .command()
        .stdin(Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?)
        .spawn()?;
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < timeout => thread::sleep(Duration::from_millis(2)),
            other => {
                let _ = child.kill();
                child.wait()?;
                return other.map(|_| None).map_err(Into::into);
            }
        }
    };
    stdout.rewind()?;
    stderr.rewind()?;
    let mut received = Output {
        status,
        stdout: Vec::new(),
        stderr: Vec::new(),
    };
    stdout.read_to_end(&mut received.stdout)?;
    stderr.read_to_end(&mut received.stderr)?;
    Ok(Some(received))
}

fn capture_spec_inner(context: &Context, spec: &CommandSpec) -> Result<String> {
    output::command(context, spec.display());
    let output = spec
        .command()
        .output()
        .with_context(|| format!("failed to execute {}", spec.program.display()))?;
    captured_stdout(spec, output)
}

pub(crate) fn captured_stdout(spec: &CommandSpec, output: Output) -> Result<String> {
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        bail!(
            "{} failed{}",
            spec.program.display(),
            if stderr.is_empty() {
                String::new()
            } else {
                format!(": {stderr}")
            }
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn replace_spec_inner(context: &Context, spec: &CommandSpec) -> Result<()> {
    output::command(context, spec.display());
    let status = spec
        .command()
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()?;
    ensure_success(status, &spec.program)
}

fn ensure_success(status: ExitStatus, program: &Path) -> Result<()> {
    if status.success() {
        Ok(())
    } else {
        bail!(
            "{} exited with status {}",
            program.display(),
            describe_status(&status)
        )
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        ffi::OsString,
        fs,
        path::PathBuf,
        thread,
        time::{Duration, Instant},
    };

    fn wait_for_file(path: &Path) -> String {
        let started_at = Instant::now();
        loop {
            if let Ok(output) = fs::read_to_string(path)
                && !output.trim().is_empty()
            {
                return output;
            }
            assert!(
                started_at.elapsed() < Duration::from_secs(2),
                "timed out waiting for {}",
                path.display()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn context(quiet: bool) -> Context {
        Context {
            verbose: false,
            quiet,
            requested_toolchain: None,
            cwd: PathBuf::from("/"),
            proxy: Default::default(),
            http: Default::default(),
            language_mode: None,
        }
    }

    #[cfg(unix)]
    #[test]
    fn bounded_capture_captures_both_streams_and_reaps_on_timeout() {
        let command =
            CommandSpec::new("sh").args(["-c", "printf output; printf diagnostic >&2; exit 7"]);
        let received = capture_before_inner(&context(true), &command, Duration::from_secs(1))
            .unwrap()
            .unwrap();
        assert_eq!(received.status.code(), Some(7));
        assert_eq!(received.stdout, b"output");
        assert_eq!(received.stderr, b"diagnostic");

        let stalled = CommandSpec::new("sh").args(["-c", "while :; do :; done"]);
        assert!(
            capture_before_inner(&context(true), &stalled, Duration::from_millis(20))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn capture_returns_stdout_and_passes_environment_variables() {
        let output = capture_with_env(
            &context(true),
            Path::new("/bin/sh"),
            ["-c", "printf '%s' \"$HAPX_TEST_VALUE\""],
            [("HAPX_TEST_VALUE", "expected")],
        )
        .unwrap();

        assert_eq!(output, "expected");
    }

    #[test]
    fn command_spec_redacts_sensitive_argument_values() {
        let spec = CommandSpec::new("/bin/tool")
            .args(["-http_proxy", "http://proxy-user:secret@proxy.example:8080"])
            .redact_argument(1);
        assert_eq!(spec.display(), "/bin/tool -http_proxy <redacted>");
        let debug = format!("{spec:?}");
        assert!(!debug.contains("secret"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
    }

    #[test]
    fn command_spec_keeps_arguments_environment_and_working_directory_together() {
        let directory = tempfile::tempdir().unwrap();
        let canonical = directory.path().canonicalize().unwrap();
        let spec = CommandSpec::new("/bin/sh")
            .args([
                "-c",
                "printf '%s|%s|%s' \"$HAPX_TEST_VALUE\" \"$PWD\" \"$1\"",
                "sh",
                "argument with spaces",
            ])
            .cwd(directory.path())
            .env("HAPX_TEST_VALUE", "configured");

        let output = capture_spec(&context(true), &spec).unwrap();

        assert_eq!(
            output,
            format!("configured|{}|argument with spaces", canonical.display())
        );
    }

    #[test]
    fn named_command_failures_keep_the_logical_tool_name() {
        let spec = CommandSpec::new("/bin/sh")
            .args(["-c", "printf 'tool failed' >&2; exit 6"])
            .named("hvigor");

        let error = run_spec(&context(true), &spec).unwrap_err().to_string();

        assert!(error.contains("hvigor failed with status"));
        assert!(error.contains("status 6"));
        assert!(error.contains("tool failed"));
    }

    #[test]
    fn capture_failure_includes_stderr_and_program_name() {
        let error = capture_with_env(
            &context(true),
            Path::new("/bin/sh"),
            ["-c", "printf 'capture failed' >&2; exit 7"],
            std::iter::empty::<(&str, &str)>(),
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("/bin/sh failed"));
        assert!(error.contains("capture failed"));
    }

    #[test]
    fn progress_run_keeps_a_quiet_success_silent_and_a_failure_reportable() {
        // A quiet run drops successful progress, which is what keeps
        // `--quiet` from turning an installation into noise.
        run_progress_inner(
            &context(true),
            &CommandSpec::new("/bin/sh").args(["-c", "printf 'ohpm progress\\n'"]),
        )
        .unwrap();

        // A tool that prints its error only on stdout must still report it:
        // this is the shape run_progress exists for.
        let failure = run_progress_inner(
            &context(true),
            &CommandSpec::new("/bin/sh")
                .args(["-c", "printf 'install failed: network'; exit 5"])
                .named("ohpm"),
        )
        .unwrap_err();
        let failure = failure
            .downcast::<CommandFailure>()
            .expect("a command failure keeps its structured form");
        assert_eq!(failure.tool(), "ohpm");
        assert_eq!(failure.status.code(), Some(5));
        assert!(failure.diagnostics.contains("install failed: network"));
        assert!(!failure.cancelled());
        assert!(failure.to_string().contains("ohpm failed with status"));
        assert!(!failure.to_string().contains("ohpm progress"));
    }

    #[test]
    fn progress_run_reports_both_streams_and_recognises_a_cancellation() {
        let error = run_progress_inner(
            &context(true),
            &CommandSpec::new("/bin/sh").args([
                "-c",
                "printf 'stdout detail'; printf 'stderr detail' >&2; exit 3",
            ]),
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("status 3"), "{message}");
        assert!(message.contains("stdout detail"), "{message}");
        assert!(message.contains("stderr detail"), "{message}");

        // A shell's signal convention (130) is a cancellation, not a tool
        // failure a caller should retry blindly.
        let cancelled = run_progress_inner(
            &context(true),
            &CommandSpec::new("/bin/sh").args(["-c", "exit 130"]),
        )
        .unwrap_err()
        .downcast::<CommandFailure>()
        .unwrap();
        assert!(cancelled.cancelled());
        let ordinary = run_progress_inner(
            &context(true),
            &CommandSpec::new("/bin/sh").args(["-c", "exit 1"]),
        )
        .unwrap_err()
        .downcast::<CommandFailure>()
        .unwrap();
        assert!(!ordinary.cancelled());
    }

    #[test]
    fn progress_run_forwards_stdout_without_failing_the_command() {
        // stdout is progress: a non-quiet run forwards it and still succeeds.
        // The forwarding target is the process's stderr, which an integration
        // test observes; here the success and the exit-status handling are the
        // contract.
        run_progress_inner(
            &context(false),
            &CommandSpec::new("/bin/sh").args(["-c", "printf 'sync progress\\n'"]),
        )
        .unwrap();
    }

    #[test]
    fn quiet_run_spec_propagates_status_and_stderr() {
        let error = run_spec(
            &context(true),
            &CommandSpec::new("/bin/sh").args(["-c", "printf 'run failed' >&2; exit 9"]),
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("status 9"));
        assert!(error.contains("run failed"));
    }

    #[test]
    fn silent_run_succeeds_with_progress_output() {
        // `hdc` writes `DumpLayout saved to:`/`FileTransfer finish` on stdout:
        // a successful silent run accepts that output without returning it.
        run_silently_inner(
            &context(true),
            &CommandSpec::new("/bin/sh").args(["-c", "printf 'FileTransfer finish, Size:75057'"]),
        )
        .unwrap();
    }

    #[test]
    fn silent_run_keeps_both_streams_of_a_failing_command() {
        let error = run_silently_inner(
            &context(true),
            &CommandSpec::new("/bin/sh").args([
                "-c",
                "printf 'DumpLayout failed: window not found'; printf 'device offline' >&2; exit 5",
            ]),
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("/bin/sh exited with status"), "{error}");
        assert!(error.contains("status 5"), "{error}");
        assert!(
            error.contains("DumpLayout failed: window not found"),
            "{error}"
        );
        assert!(error.contains("device offline"), "{error}");
    }

    #[test]
    fn silent_run_keeps_the_logical_failure_name_and_omits_silent_suffixes() {
        let silent = run_silently_inner(
            &context(true),
            &CommandSpec::new("/bin/sh").args(["-c", "exit 6"]),
        )
        .unwrap_err()
        .to_string();
        assert!(silent.ends_with("status 6"), "{silent}");

        let named = run_silently_inner(
            &context(true),
            &CommandSpec::new("/bin/sh")
                .args(["-c", "exit 7"])
                .named("hdc"),
        )
        .unwrap_err()
        .to_string();
        assert!(named.contains("hdc failed with status"), "{named}");
        assert!(named.contains("status 7"), "{named}");
    }

    #[test]
    fn stream_forwards_stdout_chunks_and_returns_captured_stderr() {
        let mut chunks = Vec::new();
        let stderr = run_streaming_spec(
            &context(true),
            &CommandSpec::new("/bin/sh").args([
                "-c",
                "printf '\\r6.5%% (154664191/2368047697 bytes)\\r'; printf 'done\\n'",
            ]),
            |chunk| chunks.extend_from_slice(chunk),
        )
        .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&chunks),
            "\r6.5% (154664191/2368047697 bytes)\rdone\n"
        );
        assert_eq!(stderr, "");

        // A clean exit can still report problems on stderr, which the caller
        // inspects because the emulator returns 0 for download errors.
        let stderr = run_streaming_spec(
            &context(true),
            &CommandSpec::new("/bin/sh").args(["-c", "printf 'warning' >&2; exit 0"]),
            |_| {},
        )
        .unwrap();
        assert_eq!(stderr, "warning");

        let error = run_streaming_spec(
            &context(true),
            &CommandSpec::new("/bin/sh").args(["-c", "printf 'stream failed' >&2; exit 4"]),
            |_| {},
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("status 4"));
        assert!(error.contains("stream failed"));
    }

    #[test]
    fn stream_with_null_stdin_gives_the_child_immediate_eof() {
        let mut chunks = Vec::new();
        let outcome = stream_with_stdin_spec(
            &context(true),
            &CommandSpec::new("/bin/sh").args([
                "-c",
                "if read line; then printf 'stdin:%s' \"$line\"; else printf 'stdin:eof'; fi",
            ]),
            StreamedStdin::Null,
            |chunk| chunks.extend_from_slice(chunk),
        )
        .unwrap();

        assert_eq!(String::from_utf8_lossy(&chunks), "stdin:eof");
        assert!(outcome.succeeded());
        assert_eq!(outcome.stderr, "");
        assert!(outcome.into_result(Path::new("/bin/sh"), None).is_ok());
    }

    #[test]
    fn streamed_outcomes_keep_the_status_stderr_and_failure_shape() {
        let outcome = stream_with_stdin_spec(
            &context(true),
            &CommandSpec::new("/bin/sh").args(["-c", "printf 'stream failed' >&2; exit 4"]),
            StreamedStdin::Null,
            |_| {},
        )
        .unwrap();

        assert!(!outcome.succeeded());
        assert_eq!(outcome.stderr, "stream failed");

        let error = stream_with_stdin_spec(
            &context(true),
            &CommandSpec::new("/bin/sh").args(["-c", "printf 'stream failed' >&2; exit 4"]),
            StreamedStdin::Null,
            |_| {},
        )
        .unwrap()
        .into_result(Path::new("/bin/sh"), None)
        .unwrap_err()
        .to_string();
        assert!(error.contains("/bin/sh failed with status"));
        assert!(error.contains("status 4"));
        assert!(error.contains("stream failed"));

        let named = stream_with_stdin_spec(
            &context(true),
            &CommandSpec::new("/bin/sh").args(["-c", "exit 4"]),
            StreamedStdin::Null,
            |_| {},
        )
        .unwrap()
        .into_result(Path::new("/bin/sh"), Some("hvigor"))
        .unwrap_err()
        .to_string();
        assert!(named.contains("hvigor failed with status"));
    }

    #[test]
    fn run_spec_uses_the_requested_working_directory() {
        let directory = tempfile::tempdir().unwrap();
        let canonical = directory.path().canonicalize().unwrap();

        run_spec(
            &context(true),
            &CommandSpec::new("/bin/sh")
                .args([
                    "-c",
                    "test \"$PWD\" = \"$1\"",
                    "sh",
                    canonical.to_str().unwrap(),
                ])
                .cwd(directory.path()),
        )
        .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_proxy_plan_registers_every_hapx_input_as_a_child_removal() {
        let plan =
            crate::proxy::ProxyConfig::resolve(
                &crate::cli::ProxyArgs::default(),
                &|name| match name {
                    "HAPX_PROXY" => Some("http://proxy.example:8080".to_owned()),
                    "HAPX_PROXY_USER" => Some("proxy-user".to_owned()),
                    "HAPX_PROXY_PASSWORD" => Some("sample-secret".to_owned()),
                    _ => None,
                },
            )
            .unwrap()
            .activate()
            .unwrap();
        let mut spec = CommandSpec::new("/bin/true");
        plan.apply_to(&mut spec);
        let command = spec.command();
        let configured: Vec<_> = command.get_envs().collect();
        for name in crate::proxy::HAPX_ENVIRONMENT {
            assert!(
                configured.contains(&(std::ffi::OsStr::new(name), None)),
                "{name} must be an explicit removal on the OS command"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn command_spec_removes_an_inherited_variable() {
        let mut spec = CommandSpec::new("/usr/bin/printenv").args(["PATH"]);
        spec.env_remove.push(OsString::from("PATH"));
        let error = capture_spec(&context(true), &spec).unwrap_err().to_string();
        assert!(error.contains("printenv failed"), "{error}");
    }

    #[test]
    fn output_tail_handles_short_and_truncated_utf8_output() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("output.log");
        fs::write(&path, "前缀-tail\n").unwrap();

        assert_eq!(output_tail(&path, 100).unwrap(), "前缀-tail");
        assert!(output_tail(&path, 6).unwrap().ends_with("tail"));
        assert_eq!(format_output_suffix(""), "");
        assert_eq!(format_output_suffix("failure"), "\nfailure");
    }

    #[test]
    fn background_environment_removes_then_assigns() {
        let mut command = Command::new("/bin/true");
        apply_background_environment(
            &mut command,
            &[(
                OsString::from("HTTP_PROXY"),
                OsString::from("http://resolved:8080"),
            )],
            &[OsString::from("HTTP_PROXY"), OsString::from("NO_PROXY")],
        );
        let configured = command.get_envs().collect::<Vec<_>>();
        assert!(configured.contains(&(OsStr::new("NO_PROXY"), None)));
        assert!(configured.contains(&(
            OsStr::new("HTTP_PROXY"),
            Some(OsStr::new("http://resolved:8080"))
        )));
    }

    #[cfg(unix)]
    #[test]
    fn background_spawn_removes_inherited_variables() {
        let directory = tempfile::tempdir().unwrap();
        let log = directory.path().join("output.log");
        // `printenv PATH` exits 1 when the variable is absent. A lost removal
        // would print the inherited PATH and exit 0, so the error status is the
        // observable proof that the removal reached the detached process.
        let error = spawn_background_with_env_and_removals(
            &context(true),
            Path::new("/usr/bin/printenv"),
            ["PATH"],
            [("HAPX_TEST_VALUE", "expected")],
            ["PATH"],
            None,
            Some(&log),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("status 1"), "{error}");
    }

    #[test]
    fn background_process_starts_in_a_separate_session() {
        let directory = tempfile::tempdir().unwrap();
        let process_info = directory.path().join("process-info");
        let output_path = directory.path().join("output.log");
        let context = Context {
            verbose: false,
            quiet: false,
            requested_toolchain: None,
            cwd: PathBuf::from("/"),
            proxy: Default::default(),
            http: Default::default(),
            language_mode: None,
        };
        let args = vec![
            OsString::from("-c"),
            OsString::from("printf '%s %s\\n' \"$$\" \"$PPID\" > \"$1\"; exec /bin/sleep 30"),
            OsString::from("sh"),
            process_info.clone().into_os_string(),
        ];
        spawn_background_with_grace(
            &context,
            Path::new("/bin/sh"),
            args,
            None,
            &output_path,
            Duration::from_millis(100),
        )
        .unwrap();

        // SAFETY: getsid only reads kernel process metadata for valid process IDs.
        let parent_session = unsafe { libc::getsid(0) };
        let info = wait_for_file(&process_info);
        let mut process_ids = info.split_whitespace();
        let background_pid = process_ids.next().unwrap().parse::<libc::pid_t>().unwrap();
        let launcher_pid = process_ids.next().unwrap().parse::<libc::pid_t>().unwrap();
        // SAFETY: background_pid came from the still-running test process.
        let background_session = unsafe { libc::getsid(background_pid) };

        assert_ne!(parent_session, -1);
        assert_ne!(background_session, -1);
        assert_ne!(background_session, parent_session);
        assert_ne!(launcher_pid, std::process::id() as libc::pid_t);
        // The detached supervisor must stay alive as the background process's
        // parent; some Emulator versions exit after their launcher disappears.
        assert_eq!(unsafe { libc::kill(launcher_pid, 0) }, 0);

        // SAFETY: background_pid came from the still-running test process.
        assert_eq!(unsafe { libc::kill(background_pid, libc::SIGTERM) }, 0);
    }

    /// The descriptor a `DocumentStore::lock_index` guard holds must not reach
    /// the daemon: `flock` belongs to the open file description, so an inherited
    /// copy keeps the index locked after the guard is dropped and the next
    /// `lock_index` blocks in `flock` instead of failing.
    #[test]
    fn a_background_child_does_not_keep_a_lock_the_caller_released() {
        use fs2::FileExt as _;

        let directory = tempfile::tempdir().unwrap();
        let lock_path = directory.path().join(".index.lock");
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        lock.lock_exclusive().unwrap();
        let pid_path = directory.path().join("background.pid");
        let output_path = directory.path().join("output.log");
        let args = vec![
            OsString::from("-c"),
            OsString::from("printf '%s' \"$$\" > \"$1\"; exec /bin/sleep 30"),
            OsString::from("sh"),
            pid_path.clone().into_os_string(),
        ];
        spawn_background_with_grace(
            &context(true),
            Path::new("/bin/sh"),
            args,
            None,
            &output_path,
            Duration::from_millis(100),
        )
        .unwrap();
        let background_pid = wait_for_file(&pid_path)
            .trim()
            .parse::<libc::pid_t>()
            .unwrap();

        // While the caller still owns the lock it must still exclude a second
        // open file description: daemonizing may not release it.
        let contended = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        assert!(
            contended.try_lock_exclusive().is_err(),
            "daemonizing released the lock its caller still holds"
        );

        // Once the caller dropped its guard, a fresh non-blocking exclusive lock
        // on the same path must become available. Blocking here is the
        // hang: a daemonized child that kept the descriptor holds the lock for its
        // whole lifetime, far longer than the deadline below. The wait exists
        // because another test's background launch runs its own `fork` on this
        // descriptor table, and the lock is only released once that child reaches
        // the sweep — a bounded window this test must not turn into a failure.
        drop(lock);
        let fresh = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match fresh.try_lock_exclusive() {
                Ok(()) => break,
                Err(error) => assert!(
                    Instant::now() < deadline,
                    ".index.lock stayed held after its owner released it: {error}"
                ),
            }
            thread::sleep(Duration::from_millis(1));
        }
        fresh.unlock().unwrap();

        // SAFETY: background_pid came from the still-running background shell.
        assert_eq!(unsafe { libc::kill(background_pid, libc::SIGTERM) }, 0);
    }

    /// The working directory is resolved before the fork and applied with a raw
    /// `chdir`, so it needs its own coverage.
    #[test]
    fn a_background_program_starts_in_the_requested_working_directory() {
        let directory = tempfile::tempdir().unwrap();
        let canonical = directory.path().canonicalize().unwrap();
        let output_path = canonical.join("output.log");

        let log = spawn_background_with_grace(
            &context(true),
            Path::new("/bin/sh"),
            ["-c", "pwd -P"],
            Some(&canonical),
            &output_path,
            Duration::from_millis(500),
        )
        .unwrap();

        assert_eq!(log.trim(), canonical.display().to_string());
    }

    #[test]
    fn discarded_background_output_never_becomes_a_log_or_error_detail() {
        let directory = tempfile::tempdir().unwrap();
        for status in [0, 1] {
            let script = format!(
                "printf 'private agreement text'; printf 'private agreement text' >&2; exit {status}"
            );
            let result = spawn_background_with_grace_and_env(
                &context(true),
                Path::new("/bin/sh"),
                ["-c", &script],
                std::iter::empty::<(&str, &str)>(),
                Some(directory.path()),
                None,
                Duration::from_millis(500),
            );
            if status == 0 {
                assert!(result.unwrap().is_empty());
            } else {
                let error = format!("{:#}", result.unwrap_err());
                assert!(error.contains("status 1"), "{error}");
                assert!(!error.contains("private agreement text"));
                assert!(!error.contains("output log"));
            }
            assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
        }
    }

    /// A launcher that cannot enter its session must surface as an error, never as
    /// a `waitpid` that never returns.
    #[test]
    fn a_background_launcher_failure_is_reported_instead_of_hanging() {
        let directory = tempfile::tempdir().unwrap();
        let output_path = directory.path().join("output.log");
        let missing = directory.path().join("missing");

        let error = spawn_background_with_grace(
            &context(true),
            Path::new("/bin/sh"),
            ["-c", "true"],
            Some(&missing),
            &output_path,
            Duration::from_millis(100),
        )
        .unwrap_err()
        .to_string();

        assert!(
            error.contains("daemon launcher exited with status"),
            "a launcher that cannot change directory must fail deterministically: {error}"
        );
    }

    /// The other half of the same constraint: the sweep in
    /// `detach_into_background_session` drops what the daemon did not ask for
    /// while the program it launches keeps working standard streams. The marker
    /// is opened without `FD_CLOEXEC`, which is exactly what `fork` hands over
    /// and what `FD_CLOEXEC` on the lock cannot fix, because the supervisor never
    /// execs.
    #[test]
    fn a_background_child_inherits_only_the_descriptors_it_was_given() {
        let directory = tempfile::tempdir().unwrap();
        let output_path = directory.path().join("output.log");
        let observed = directory.path().join("descriptors.txt");
        let marker = File::open("/dev/null").unwrap();
        let target: RawFd = 128;
        // SAFETY: `F_GETFD` only reads descriptor flags.
        assert!(
            unsafe { libc::fcntl(target, libc::F_GETFD) } < 0,
            "descriptor {target} must be free before this test claims it"
        );
        // SAFETY: `marker` is open and `target` was just verified free.
        assert_eq!(unsafe { libc::dup2(marker.as_raw_fd(), target) }, target);
        let args = vec![
            OsString::from("-c"),
            OsString::from(
                "if [ -e /dev/fd/$1 ]; then printf 'inherited' > \"$2\"; \
                 else printf 'dropped' > \"$2\"; fi; \
                 printf 'out\\n'; printf 'err\\n' >&2",
            ),
            OsString::from("sh"),
            OsString::from(target.to_string()),
            observed.clone().into_os_string(),
        ];

        let log = spawn_background_with_grace(
            &context(true),
            Path::new("/bin/sh"),
            args,
            None,
            &output_path,
            Duration::from_millis(500),
        )
        .unwrap();

        assert_eq!(
            wait_for_file(&observed),
            "dropped",
            "the daemon passed an inherited descriptor on to its program"
        );
        assert!(
            log.contains("out"),
            "stdout must still reach the log: {log}"
        );
        assert!(
            log.contains("err"),
            "stderr must still reach the log: {log}"
        );
        // SAFETY: closing the descriptor this test opened.
        unsafe { libc::close(target) };
    }

    /// The sweep may not cut the streams the daemon hands its program: stdin is
    /// `/dev/null`, and stdout and stderr are the output log.
    #[test]
    fn a_background_program_keeps_the_standard_streams_it_needs() {
        let directory = tempfile::tempdir().unwrap();
        let output_path = directory.path().join("output.log");

        let log = spawn_background_with_grace(
            &context(true),
            Path::new("/bin/sh"),
            [
                "-c",
                "if read line; then printf 'read:%s\\n' \"$line\"; else printf 'eof\\n'; fi; \
                 printf 'out\\n'; printf 'err\\n' >&2",
            ],
            None,
            &output_path,
            Duration::from_millis(500),
        )
        .unwrap();

        assert!(
            log.contains("eof"),
            "stdin must be an empty /dev/null: {log}"
        );
        assert!(
            log.contains("out"),
            "stdout must still reach the log: {log}"
        );
        assert!(
            log.contains("err"),
            "stderr must still reach the log: {log}"
        );
    }

    #[test]
    fn background_stderr_is_captured_during_startup() {
        let directory = tempfile::tempdir().unwrap();
        let output_path = directory.path().join("output.log");
        let context = Context {
            verbose: false,
            quiet: false,
            requested_toolchain: None,
            cwd: PathBuf::from("/"),
            proxy: Default::default(),
            http: Default::default(),
            language_mode: None,
        };
        let stderr = spawn_background_with_grace(
            &context,
            Path::new("/bin/sh"),
            ["-c", "echo emulator failed >&2"],
            None,
            &output_path,
            Duration::from_millis(500),
        )
        .unwrap();

        assert_eq!(stderr, "emulator failed");
    }

    #[test]
    fn background_failure_during_startup_includes_stderr() {
        let directory = tempfile::tempdir().unwrap();
        let output_path = directory.path().join("output.log");
        let context = Context {
            verbose: false,
            quiet: false,
            requested_toolchain: None,
            cwd: PathBuf::from("/"),
            proxy: Default::default(),
            http: Default::default(),
            language_mode: None,
        };

        let error = spawn_background_with_grace(
            &context,
            Path::new("/bin/sh"),
            ["-c", "echo emulator failed >&2; exit 9"],
            None,
            &output_path,
            Duration::from_millis(500),
        )
        .unwrap_err();

        assert!(error.to_string().contains("emulator failed"));
    }

    #[test]
    fn describe_status_renders_a_bare_code() {
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 7"])
            .status()
            .unwrap();
        assert_eq!(describe_status(&status), "7");
    }

    #[cfg(unix)]
    #[test]
    fn describe_status_keeps_the_signal_description() {
        use std::os::unix::process::ExitStatusExt as _;
        let status = ExitStatus::from_raw(15);
        assert!(
            describe_status(&status).starts_with("signal: 15"),
            "{}",
            describe_status(&status)
        );
    }
}
