// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! On-demand performance capture for ordinary debug and release runs.
//!
//! # What this module owns
//!
//! `hapx --perf-record` turns one ordinary run into a shareable report. The flag
//! is opt-in and global: without it nothing here runs — no sampler thread, no
//! helper process, no file, no allocation of a recorder. When it is present the
//! flow is the issue's discovery → plan → execute shape:
//!
//! 1. [`Request::resolve`] turns the parsed flags into a request (canonical
//!    kinds, absolute output path) and never touches the filesystem;
//! 2. [`Session::start`] probes the platform capabilities, resolves the final
//!    path, preflights the destination and only then starts the sampler thread;
//! 3. [`capture`] installs the process-wide hooks, runs the business command and
//!    finalises the report;
//! 4. [`Recorder::publish`] writes the ZIP and prints its absolute path and
//!    completeness on **stderr**, leaving stdout to the command's own protocol.
//!
//! # Capabilities and honest degradation
//!
//! The **memory** series (macOS/Linux/Windows RSS plus the counted heap the
//! registered allocator maintains) is available on all three. The **CPU** series
//! (thread-level stack sampling; see [`cpu`]) is available on macOS and Linux.
//! Linux probes `perf_event_open` first and falls back to an unprivileged
//! self-signal sampler; the manifest names the backend and, for the fallback,
//! why the preferred one was refused. Windows has no CPU backend, so `cpu` is
//! reported as `unsupported` with its reason, never faked. A request naming a
//! kind this build cannot capture fails **before** the business command runs,
//! whichever spelling was used.
//!
//! # Exit-status table
//!
//! | business command | report | process status |
//! | --- | --- | --- |
//! | success | written | `0` |
//! | success | failed to write | non-zero, and stderr names the failed report |
//! | failure | written | the command's own non-zero status is preserved |
//! | failure | failed to write | the command's status is preserved; the report failure is reported |
//! | `SIGINT` | best effort | the signal still ends the process (see [`signals`]) |
//!
//! `SIGKILL` and a system crash are explicitly not covered: no process can write
//! a report it never got to run.
//!
//! # Data minimisation
//!
//! The recorder keeps scalars only — a stage name, a tool's logical name, a
//! duration, byte readings, identifiers — never an argument, an environment
//! value, child output or an absolute path; the documents are rendered from those
//! scalars alone (see [`report`]).

mod cpu;
mod memory;
mod report;
mod signals;
mod time;
mod zip;

#[cfg(test)]
mod tests;

use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, bail};

use crate::{
    cli::{PerfArgs, PerfKind},
    output::{self, UsageError},
    perf::{
        cpu::ThreadSample,
        memory::Sample,
        report::{
            BinaryIdentity, CpuStats, EndReason, EndState, ReportInput, Span, SpanKind,
            SpanOutcome, Target, Unsupported,
        },
        time::local_stamp,
    },
    process::CommandSpec,
};

/// A report that has been published, or the reason it could not be.
type Published = std::result::Result<PathBuf, String>;

/// The most attempts the default file name makes before giving up on a collision.
const DEFAULT_NAME_ATTEMPTS: u32 = 100;

/// One validated capture request.
#[derive(Clone, Debug)]
pub(crate) struct Request {
    /// Canonical, deduplicated kinds in report order (`cpu` before `memory`).
    kinds: Vec<PerfKind>,
    /// The custom report file, already absolute, or `None` for the default name.
    output: Option<PathBuf>,
    /// The working directory the process started in, before `-C` was applied.
    startup_cwd: PathBuf,
}

impl Request {
    /// Resolve the global flags into a request, or `None` when capture is off.
    ///
    /// Pure: no directory is created, no file is probed and no clock is read.
    pub(crate) fn resolve(args: &PerfArgs, startup_cwd: &Path) -> Result<Option<Self>> {
        let Some(kinds) = args.perf_record.as_ref() else {
            if args.perf_output.is_some() {
                // clap already enforces this dependency; the check keeps the
                // invariant true for a caller that builds `PerfArgs` directly.
                return Err(UsageError(
                    "--perf-output needs --perf-record: the flag names where the report goes, not \
                     a directory to watch"
                        .to_owned(),
                )
                .into());
            }
            return Ok(None);
        };
        let mut kinds = kinds.clone();
        kinds.sort_unstable();
        kinds.dedup();
        if kinds.is_empty() {
            return Err(UsageError(
                "--perf-record needs at least one kind: cpu or memory".to_owned(),
            )
            .into());
        }
        let output = match args.perf_output.as_deref() {
            Some(path) => Some(absolute_output_path(path, startup_cwd)?),
            None => None,
        };
        Ok(Some(Self {
            kinds,
            output,
            startup_cwd: startup_cwd.to_path_buf(),
        }))
    }

    /// The canonical requested kinds.
    #[cfg(test)]
    fn kinds(&self) -> &[PerfKind] {
        &self.kinds
    }
}

/// Resolve a custom `--perf-output` value against the startup directory.
///
/// The contract is a **file** path: a directory, an empty value, a path with a
/// `.`/`..` component or a non-`.zip` extension is refused here, before anything
/// runs.
fn absolute_output_path(path: &Path, startup_cwd: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(
            UsageError("--perf-output must be a file path, not an empty value".to_owned()).into(),
        );
    }
    if !report::is_file_shaped(path) {
        return Err(UsageError(format!(
            "--perf-output must be a file path, not a directory: {}",
            path.display()
        ))
        .into());
    }
    let extension = path.extension().and_then(OsStr::to_str).unwrap_or_default();
    if !extension.eq_ignore_ascii_case("zip") {
        return Err(UsageError(format!(
            "--perf-output must name a .zip file: {}",
            path.display()
        ))
        .into());
    }
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        startup_cwd.join(path)
    };
    // Drop redundant `.` components so the absolute path stderr prints is the
    // one a person would type. `..` is left alone: resolving it here would
    // disagree with the OS about symlinks.
    let absolute = joined
        .components()
        .filter(|component| !matches!(component, std::path::Component::CurDir))
        .collect::<PathBuf>();
    if absolute.is_dir() {
        return Err(UsageError(format!(
            "--perf-output points at a directory, not a file: {}",
            absolute.display()
        ))
        .into());
    }
    Ok(absolute)
}

/// Everything one capture was planned to do, resolved before the command runs.
struct Plan {
    requested: Vec<PerfKind>,
    enabled: Vec<PerfKind>,
    unsupported: Vec<Unsupported>,
    memory_source: Option<String>,
    memory_unavailable: Option<String>,
    /// The probed CPU backend, when the plan enabled `cpu`.
    cpu_capability: Option<cpu::Capability>,
    cpu_unavailable: Option<String>,
    output: PathBuf,
    custom_output: bool,
    /// The default name without its `.zip`, kept so a collision found later can
    /// add a suffix instead of failing.
    default_base: Option<String>,
    interval: Duration,
    max_samples: usize,
}

impl Plan {
    /// Whether every requested kind will be captured.
    fn complete(&self) -> bool {
        self.enabled.len() == self.requested.len()
    }

    fn samples_memory(&self) -> bool {
        self.enabled.contains(&PerfKind::Memory)
    }

    fn samples_cpu(&self) -> bool {
        self.enabled.contains(&PerfKind::Cpu)
    }

    /// The short completeness phrase stderr carries.
    fn completeness(&self) -> String {
        if self.complete() {
            return "complete".to_owned();
        }
        let missing = self
            .unsupported
            .iter()
            .map(|entry| entry.kind.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let enabled = self
            .enabled
            .iter()
            .map(|kind| kind.as_str())
            .collect::<Vec<_>>()
            .join(",");
        format!("incomplete: {missing} unsupported; recorded {enabled} only, see manifest.json")
    }
}

/// Discover the platform capabilities for `request` and build the plan.
///
/// The probe is the same call the sampler will use, so "available" is an
/// observation, not a platform table.
#[cfg(test)]
fn plan(request: &Request) -> Result<Plan> {
    plan_with(request, cpu::available)
}

/// [`plan`] with an injectable CPU probe, so the both-refused refusal path can
/// be exercised hermetically without a host that refuses both samplers.
fn plan_with<P>(request: &Request, cpu_probe: P) -> Result<Plan>
where
    P: FnOnce() -> Result<cpu::Capability, String>,
{
    let mut enabled = Vec::new();
    let mut unsupported = Vec::new();
    let mut memory_source = None;
    let mut memory_unavailable = None;
    // Probe memory even when only `cpu` was requested: the error message's
    // alternative (`--perf-record=memory`) is only useful where this build can
    // actually read memory, and on a target with no capturable kind the message
    // must say so instead of suggesting a flag that also fails.
    let memory_probe = memory::rss_bytes();
    let memory_available = memory_probe.is_ok();
    if request.kinds.contains(&PerfKind::Memory) {
        match memory_probe {
            Ok(_) => {
                enabled.push(PerfKind::Memory);
                memory_source = Some(memory::RSS_SOURCE.to_owned());
            }
            Err(reason) => {
                // On a target outside this release's support matrix the reader's
                // own refusal is joined by the matrix note, so the message names
                // both the immediate cause and the platform gap.
                let reason = if cfg!(any(
                    target_os = "macos",
                    target_os = "linux",
                    target_os = "windows"
                )) {
                    reason
                } else {
                    format!("{reason}; {}", memory::UNSUPPORTED_PLATFORM_REASON)
                };
                memory_unavailable = Some(reason.clone());
                unsupported.push(Unsupported {
                    kind: PerfKind::Memory,
                    reason,
                });
            }
        }
    }
    let mut cpu_capability = None;
    let mut cpu_unavailable = None;
    if request.kinds.contains(&PerfKind::Cpu) {
        match cpu_probe() {
            Ok(capability) => {
                enabled.push(PerfKind::Cpu);
                cpu_capability = Some(capability);
            }
            Err(reason) => {
                cpu_unavailable = Some(reason.clone());
                unsupported.push(Unsupported {
                    kind: PerfKind::Cpu,
                    reason,
                });
            }
        }
    }
    enabled.sort_unstable();
    if !unsupported.is_empty() {
        let names = request
            .kinds
            .iter()
            .map(|kind| kind.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let reasons = unsupported
            .iter()
            .map(|entry| format!("{}: {}", entry.kind.as_str(), entry.reason))
            .collect::<Vec<_>>()
            .join("; ");
        let alternatives = if !enabled.is_empty() {
            format!(
                "; use --perf-record={} for the capability this build does have",
                enabled
                    .iter()
                    .map(|kind| kind.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            )
        } else if memory_available {
            "; use --perf-record=memory for the capability this build does have".to_owned()
        } else {
            "; no capability this build has is capturable on this target, so no capture is possible \
             here (see the support matrix in docs/commands.md)"
                .to_owned()
        };
        // Every request is held to the issue's rule: if any named capability is
        // unavailable, the command does not run. Slice B removed the bare-flag
        // exception together with the missing CPU backend. A request with
        // nothing capturable fails for the same reason (and says so).
        return Err(UsageError(format!(
            "--perf-record={names} cannot be captured by this build, so the command did not run \
             ({reasons}){alternatives}"
        ))
        .into());
    }
    let (output, default_base) = match &request.output {
        Some(path) => (path.clone(), None),
        None => {
            let (path, base) = default_output_path(
                &request.startup_cwd,
                &local_stamp(SystemTime::now()),
                std::process::id(),
            )?;
            (path, Some(base))
        }
    };
    Ok(Plan {
        requested: request.kinds.clone(),
        enabled,
        unsupported,
        memory_source,
        memory_unavailable,
        cpu_capability,
        cpu_unavailable,
        custom_output: request.output.is_some(),
        output,
        default_base,
        interval: memory::SAMPLE_INTERVAL,
        max_samples: memory::MAX_SAMPLES,
    })
}

/// The documented default name: `hapx-perf-<local time>.<ms><offset>-<pid>.zip`.
///
/// Returns the file name **base** (without `.zip`) as well, so a collision found
/// later — after the plan, before the publish — can add a suffix instead of
/// failing. The scan is bounded so a directory full of reports produces an error
/// instead of an endless search.
fn default_output_path(
    directory: &Path,
    stamp: &crate::perf::time::LocalStamp,
    pid: u32,
) -> Result<(PathBuf, String)> {
    let token = stamp.file_token();
    let base = format!("hapx-perf-{token}-{pid}");
    for attempt in 0..DEFAULT_NAME_ATTEMPTS {
        let name = default_file_name(&base, attempt);
        let candidate = directory.join(name);
        if !candidate.exists() {
            return Ok((candidate, base));
        }
    }
    Err(UsageError(format!(
        "cannot find an unused report name in {} after {DEFAULT_NAME_ATTEMPTS} attempts",
        directory.display()
    ))
    .into())
}

/// The `attempt`-th candidate name for a default base (`-1`, `-2`, … suffixes).
fn default_file_name(base: &str, attempt: u32) -> String {
    if attempt == 0 {
        format!("{base}.zip")
    } else {
        format!("{base}-{attempt}.zip")
    }
}

/// Refuse an unusable destination before the business command runs.
///
/// Creates missing parent directories, refuses an existing file (a custom path
/// conflict is an error, never an overwrite) and proves the directory accepts a
/// new file with a probe that is removed again. A **default** name that appeared
/// between the plan and this check is not a user conflict: the candidate is
/// advanced to the next free suffix, so the documented "a collision adds a
/// unique suffix" rule also holds in that window.
fn preflight(plan: &mut Plan) -> Result<()> {
    if !plan.custom_output && plan.output.exists() {
        let base = plan
            .default_base
            .clone()
            .unwrap_or_else(|| "hapx-perf".to_owned());
        let directory = plan
            .output
            .parent()
            .filter(|directory| !directory.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let mut advanced = false;
        for attempt in 1..DEFAULT_NAME_ATTEMPTS {
            let candidate = directory.join(default_file_name(&base, attempt));
            if !candidate.exists() {
                plan.output = candidate;
                advanced = true;
                break;
            }
        }
        if !advanced {
            return Err(UsageError(format!(
                "cannot find an unused report name in {} after {DEFAULT_NAME_ATTEMPTS} attempts",
                directory.display()
            ))
            .into());
        }
    }
    let path = plan.output.clone();
    if path.exists() {
        if path.is_dir() {
            return Err(UsageError(format!(
                "the report path points at a directory: {}",
                path.display()
            ))
            .into());
        }
        return Err(UsageError(format!(
            "{} already exists; a performance report never overwrites an existing file",
            path.display()
        ))
        .into());
    }
    let parent = path
        .parent()
        .filter(|directory| !directory.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|error| {
        UsageError(format!(
            "cannot create the report directory {}: {error}",
            parent.display()
        ))
    })?;
    let probe = parent.join(format!(
        ".hapx-perf-probe-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.subsec_nanos())
            .unwrap_or_default()
    ));
    let opened = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe);
    match opened {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            Ok(())
        }
        Err(error) => Err(UsageError(format!(
            "the performance report cannot be written in {}: {error}",
            parent.display()
        ))
        .into()),
    }
}

/// Where a `SIGINT` came from, which decides who owns the exit status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Interruption {
    /// This module's handler fired; the sampler re-raises and the signal ends
    /// the process.
    Signal,
    /// The command's own cooperative handler fired (`hapx check`); the command
    /// keeps its documented exit code.
    Cooperative,
}

/// The interruption the process has observed, whichever handler set it.
///
/// This module's handler is the first source; a command that replaced it with
/// its own cooperative handler ([`crate::interrupt`], used by `hapx check` and
/// `hapx fmt`) is the second. The first is a signal that ends the process, the
/// second keeps the command's own exit code.
fn observed_interruption() -> Option<Interruption> {
    if signals::observed() {
        Some(Interruption::Signal)
    } else if crate::interrupt::interrupted() {
        Some(Interruption::Cooperative)
    } else {
        None
    }
}

/// The process-wide recorder one active capture owns.
struct Recorder {
    plan: Plan,
    started_wall: SystemTime,
    started_instant: Instant,
    samples: Mutex<Vec<Sample>>,
    dropped_samples: AtomicU64,
    /// The CPU sampler, when `cpu` is enabled and its backend initialized
    /// before the business command ran.
    cpu_sampler: Option<Mutex<cpu::Sampler>>,
    cpu_samples: Mutex<Vec<ThreadSample>>,
    cpu_modules: Mutex<Vec<cpu::Module>>,
    cpu_stats: Mutex<CpuStats>,
    cpu_dropped_samples: AtomicU64,
    spans: Mutex<Vec<Span>>,
    open_stages: Mutex<Vec<OpenStage>>,
    stopped: AtomicBool,
    interruption: Mutex<Option<Interruption>>,
    finalized: Mutex<Option<Published>>,
    write_lock: Mutex<()>,
    /// The path the report will be published to. It starts at the plan's path
    /// and moves to the next free default suffix if a collision appears between
    /// the preflight and the publish.
    output: Mutex<PathBuf>,
    binary: Result<BinaryIdentity, String>,
}

/// One stage that is still running.
struct OpenStage {
    name: String,
}

impl Recorder {
    fn new(plan: Plan, cpu_sampler: Option<cpu::Sampler>) -> Self {
        let output = Mutex::new(plan.output.clone());
        Self {
            plan,
            started_wall: SystemTime::now(),
            started_instant: Instant::now(),
            samples: Mutex::new(Vec::new()),
            dropped_samples: AtomicU64::new(0),
            cpu_sampler: cpu_sampler.map(Mutex::new),
            cpu_samples: Mutex::new(Vec::new()),
            cpu_modules: Mutex::new(Vec::new()),
            cpu_stats: Mutex::new(CpuStats::default()),
            cpu_dropped_samples: AtomicU64::new(0),
            spans: Mutex::new(Vec::new()),
            open_stages: Mutex::new(Vec::new()),
            stopped: AtomicBool::new(false),
            interruption: Mutex::new(None),
            finalized: Mutex::new(None),
            write_lock: Mutex::new(()),
            output,
            binary: binary_identity(),
        }
    }

    /// The interruption this capture must report, including a flag the sampler
    /// thread never observed.
    ///
    /// The sampler checks every 50 ms, but a command can return or exit inside
    /// that window, and `hapx check`/`fmt` replace this module's handler with
    /// their own cooperative one. Reading both sources here is what keeps a
    /// Ctrl-C from being recorded as `completed` and from losing the signal's
    /// exit status.
    fn effective_interruption(&self) -> Option<Interruption> {
        self.interruption().or_else(observed_interruption)
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started_instant.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Take one observation from the sampler thread, honouring the sample cap.
    fn sample_now(&self) {
        self.sample_memory_now();
        self.sample_cpu_now(true);
    }

    /// Take the capture's opening observation on the main thread.
    ///
    /// The main thread must be part of a short run's profile; only the sampler
    /// thread's own stack is skipped.
    fn sample_opening(&self) {
        self.sample_memory_now();
        self.sample_cpu_now(false);
    }

    fn sample_memory_now(&self) {
        if !self.plan.samples_memory() {
            return;
        }
        let (counted_live, counted_peak) = memory::counted_heap();
        let sample = Sample {
            elapsed_ms: self.elapsed_ms(),
            rss_bytes: memory::rss_bytes().ok(),
            counted_live_bytes: counted_live,
            counted_peak_bytes: counted_peak,
        };
        let mut samples = lock(&self.samples);
        if samples.len() >= self.plan.max_samples {
            self.dropped_samples.fetch_add(1, Ordering::Relaxed);
        } else {
            samples.push(sample);
        }
    }

    /// Sample every thread's stack once, honouring the sample and record caps.
    fn sample_cpu_now(&self, skip_caller: bool) {
        let Some(sampler) = &self.cpu_sampler else {
            return;
        };
        let elapsed_ms = self.elapsed_ms();
        let tick = lock(sampler).tick(elapsed_ms, skip_caller);
        if !tick.modules.is_empty() {
            *lock(&self.cpu_modules) = tick.modules;
        }
        if tick.dropped_samples > 0 {
            self.cpu_dropped_samples
                .fetch_add(tick.dropped_samples, Ordering::Relaxed);
        }
        {
            let mut stats = lock(&self.cpu_stats);
            stats.frames += tick.stats.frames;
            stats.unmapped_frames += tick.stats.unmapped_frames;
            stats.ring_overruns += tick.stats.ring_overruns;
            stats.truncated_stacks += tick.stats.truncated_stacks;
            stats.thread_state_failures += tick.stats.thread_state_failures;
            stats.deepest_stack = stats.deepest_stack.max(tick.stats.deepest_stack);
        }
        let mut samples = lock(&self.cpu_samples);
        if samples.len() >= cpu::MAX_SAMPLES {
            self.cpu_dropped_samples.fetch_add(
                u64::try_from(tick.samples.len()).unwrap_or(0),
                Ordering::Relaxed,
            );
            return;
        }
        samples.extend(tick.samples);
    }

    /// Record a stage that is starting; returns the span index to close.
    fn begin_stage(&self, name: &str) -> usize {
        let parent = lock(&self.open_stages).last().map(|open| open.name.clone());
        let mut spans = lock(&self.spans);
        let index = spans.len();
        spans.push(Span {
            kind: SpanKind::Stage,
            name: name.to_owned(),
            parent,
            start_ms: self.elapsed_ms(),
            duration_ms: 0,
            outcome: SpanOutcome::Unfinished,
        });
        drop(spans);
        lock(&self.open_stages).push(OpenStage {
            name: name.to_owned(),
        });
        index
    }

    /// Close the stage `begin_stage` opened.
    fn end_stage(&self, index: usize, succeeded: bool) {
        lock(&self.open_stages).pop();
        let mut spans = lock(&self.spans);
        if let Some(span) = spans.get_mut(index) {
            span.duration_ms = self.elapsed_ms().saturating_sub(span.start_ms);
            span.outcome = if succeeded {
                SpanOutcome::Ok
            } else {
                SpanOutcome::Failed
            };
        }
    }

    /// Record an external tool that is starting.
    fn begin_external(&self, label: &str) -> usize {
        let parent = lock(&self.open_stages).last().map(|open| open.name.clone());
        let mut spans = lock(&self.spans);
        let index = spans.len();
        spans.push(Span {
            kind: SpanKind::External,
            name: label.to_owned(),
            parent,
            start_ms: self.elapsed_ms(),
            duration_ms: 0,
            outcome: SpanOutcome::Unfinished,
        });
        index
    }

    /// Close the external tool `begin_external` opened.
    fn end_external(&self, index: usize, succeeded: bool) {
        let mut spans = lock(&self.spans);
        if let Some(span) = spans.get_mut(index) {
            span.duration_ms = self.elapsed_ms().saturating_sub(span.start_ms);
            span.outcome = if succeeded {
                SpanOutcome::Ok
            } else {
                SpanOutcome::Failed
            };
        }
    }

    /// Note the source of an observed `SIGINT`; the first observation wins.
    fn note_interruption(&self, source: Interruption) {
        let mut interruption = lock(&self.interruption);
        if interruption.is_none() {
            *interruption = Some(source);
        }
    }

    fn interruption(&self) -> Option<Interruption> {
        *lock(&self.interruption)
    }

    /// Write the report once, print its stderr note once, and return the path.
    ///
    /// Every caller — the normal completion path, the checker's own exit and the
    /// interrupt path — goes through here, so the archive is written exactly once
    /// even when a `SIGINT` races the business command's return.
    fn publish(&self, end: EndState) -> Published {
        let _writing = lock(&self.write_lock);
        if let Some(cached) = lock(&self.finalized).as_ref() {
            return cached.clone();
        }
        let result = self.write_report(end);
        match &result {
            Ok(path) => output::stderr_line(format!(
                "perf report: {} ({})",
                path.display(),
                self.plan.completeness()
            )),
            Err(reason) => output::stderr_line(format!("perf report: not written: {reason}")),
        }
        lock(&self.finalized).replace(result.clone());
        result
    }

    fn write_report(&self, end: EndState) -> Published {
        if self.plan.samples_memory() && lock(&self.samples).is_empty() {
            // A run shorter than one interval still gets a closing reading, so a
            // valid memory report is never empty. (An empty series is a state the
            // renderer handles; the runtime never chooses it.)
            self.sample_memory_now();
        }
        if self.plan.samples_cpu() && lock(&self.cpu_samples).is_empty() {
            // The sampler thread may not have run at all in a very short run;
            // one final stack sample keeps the enabled kind honest.
            self.sample_cpu_now(false);
        }
        let samples = lock(&self.samples).clone();
        let spans = lock(&self.spans).clone();
        let cpu_samples = lock(&self.cpu_samples).clone();
        let cpu_modules = lock(&self.cpu_modules).clone();
        let cpu_stats = *lock(&self.cpu_stats);
        let cpu_capability = self.plan.cpu_capability.as_ref();
        let input = ReportInput {
            requested: &self.plan.requested,
            enabled: &self.plan.enabled,
            unsupported: &self.plan.unsupported,
            memory_source: self.plan.memory_source.as_deref(),
            memory_unavailable: self.plan.memory_unavailable.as_deref(),
            cpu_source: cpu_capability.map(|capability| capability.source),
            cpu_unavailable: self.plan.cpu_unavailable.as_deref(),
            cpu_backend: cpu_capability.map(|capability| capability.backend.as_str()),
            cpu_unwind_note: cpu_capability.map(|capability| capability.unwind_note),
            cpu_authorization: cpu_capability.map(|capability| capability.authorization),
            cpu_fallback_note: cpu_capability
                .and_then(|capability| capability.fallback_note.as_deref()),
            cpu_samples: &cpu_samples,
            cpu_modules: &cpu_modules,
            cpu_stats,
            cpu_dropped_samples: self.cpu_dropped_samples.load(Ordering::Relaxed),
            system_peak: memory::system_peak_rss_bytes(),
            samples: &samples,
            spans: &spans,
            dropped_samples: self.dropped_samples.load(Ordering::Relaxed),
            interval_ms: u64::try_from(self.plan.interval.as_millis()).unwrap_or(u64::MAX),
            max_samples: self.plan.max_samples,
            started_wall: self.started_wall,
            ended_wall: SystemTime::now(),
            elapsed_ms: self.elapsed_ms(),
            end,
            binary: self.binary.clone(),
            target: target(),
            complete: self.plan.complete(),
        };
        let bytes = report::archive(&input)?;
        self.publish_bytes(&bytes)
    }

    /// Publish the archive, advancing a **default** name past a collision.
    ///
    /// A custom path is the user's: a collision there is an error. A default name
    /// is this program's own, so the documented "a collision adds a unique
    /// suffix" rule also covers the narrow window between the preflight and the
    /// publish, where another run can claim the name.
    fn publish_bytes(&self, bytes: &[u8]) -> Published {
        let mut attempt = 0u32;
        loop {
            let path = lock(&self.output).clone();
            match report::publish(bytes, &path) {
                Ok(()) => return Ok(path),
                Err(mut error)
                    if error.conflict
                        && !self.plan.custom_output
                        && attempt < DEFAULT_NAME_ATTEMPTS =>
                {
                    // The collision is the program's own naming, and this run will
                    // publish successfully under the next suffix: the failed
                    // attempt's scratch archive is no longer recoverable data, so
                    // remove it instead of leaving a hidden file behind. A final
                    // failure still keeps the last one and names it.
                    if let Some(temporary) = error.temporary.take() {
                        let _ = fs::remove_file(temporary);
                    }
                    attempt += 1;
                    let base = self
                        .plan
                        .default_base
                        .clone()
                        .unwrap_or_else(|| "hapx-perf".to_owned());
                    let next = path.with_file_name(default_file_name(&base, attempt));
                    *lock(&self.output) = next;
                }
                Err(error) => return Err(error.to_string()),
            }
        }
    }
}

/// Lock a mutex, treating a poisoned lock as usable.
///
/// The guarded values are plain recordings; a panic elsewhere must not turn a
/// diagnostic report into an error.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The process's one active capture, for the hooks the command and process
/// layers call. Empty when capture is off, which is what keeps those hooks free.
static ACTIVE: Mutex<Option<Arc<Recorder>>> = Mutex::new(None);

fn active() -> Option<Arc<Recorder>> {
    lock(&ACTIVE).clone()
}

/// Removes the active recorder when the business command returns.
struct ActiveCapture;

impl ActiveCapture {
    fn install(recorder: Arc<Recorder>) -> Self {
        lock(&ACTIVE).replace(recorder);
        Self
    }
}

impl Drop for ActiveCapture {
    fn drop(&mut self) {
        lock(&ACTIVE).take();
    }
}

/// The sampler loop: one observation per interval, plus interrupt detection.
fn sample_loop(recorder: Arc<Recorder>) {
    loop {
        if recorder.stopped.load(Ordering::Acquire) {
            return;
        }
        recorder.sample_now();
        if let Some(source) = observed_interruption() {
            recorder.note_interruption(source);
            if source == Interruption::Signal {
                let end = EndState {
                    reason: EndReason::Interrupted,
                    exit_code: None,
                    signal: Some("SIGINT"),
                };
                let _ = recorder.publish(end);
                // The report is on disk; now let the signal end the process the
                // way the user's shell expects.
                signals::terminate_from_sigint();
            }
            // A cooperative interrupt belongs to the command (`hapx check`):
            // it keeps its documented status, and its own exit writes the report
            // with the code it actually chose.
            return;
        }
        thread::sleep(recorder.plan.interval);
    }
}

/// One capture in progress.
pub(crate) struct Session {
    recorder: Arc<Recorder>,
    sampler: Option<JoinHandle<()>>,
    signals_installed: bool,
    finished: bool,
}

impl Session {
    /// Resolve capabilities, the destination and start the sampler thread.
    ///
    /// Every failure here happens **before** the business command runs, which is
    /// exactly what the capture contract asks for.
    #[cfg(test)]
    fn start(request: &Request) -> Result<Self> {
        Self::start_with(request, cpu::available)
    }

    /// [`Session::start`] with an injectable CPU probe for the refusal test.
    fn start_with<P>(request: &Request, cpu_probe: P) -> Result<Self>
    where
        P: FnOnce() -> Result<cpu::Capability, String>,
    {
        let mut plan = plan_with(request, cpu_probe)?;
        preflight(&mut plan)?;
        // The CPU sampler is built before the business command runs: a failure
        // here is a capture failure the contract requires to happen up front,
        // not a partial report discovered at the end.
        let cpu_sampler = if plan.samples_cpu() {
            let capability = plan.cpu_capability.clone().ok_or_else(|| {
                anyhow::anyhow!(
                    "starting the CPU stack sampler failed: the plan enabled cpu without a probed \
                     backend"
                )
            })?;
            Some(cpu::Sampler::new(capability).map_err(|reason| {
                anyhow::anyhow!("starting the CPU stack sampler failed: {reason}")
            })?)
        } else {
            None
        };
        let recorder = Arc::new(Recorder::new(plan, cpu_sampler));
        // Take one observation before the business command starts. A run
        // shorter than one interval would otherwise finish with an enabled
        // capability and no sample at all; this is the same "a short run still
        // gets one reading" rule the memory series follows.
        recorder.sample_opening();
        let sampler = if recorder.plan.samples_memory() || recorder.plan.samples_cpu() {
            let sampler = Arc::clone(&recorder);
            Some(
                thread::Builder::new()
                    .name("hapx-perf".to_owned())
                    .spawn(move || sample_loop(sampler))
                    .map_err(|error| {
                        anyhow::anyhow!("starting the performance sampler failed: {error}")
                    })?,
            )
        } else {
            None
        };
        Ok(Self {
            recorder,
            sampler,
            signals_installed: false,
            finished: false,
        })
    }

    /// Stop and join the sampler thread.
    fn stop_sampler(&mut self) {
        self.recorder.stopped.store(true, Ordering::Release);
        if let Some(sampler) = self.sampler.take() {
            let _ = sampler.join();
        }
    }

    /// Stop sampling, write the report and apply the exit-status table.
    fn finish(mut self, business: Result<()>) -> Result<()> {
        self.finished = true;
        self.stop_sampler();
        // Read the flags here as well as in the sampler: a command can return
        // inside the sampler's 50 ms window, and the checker/formatter replace
        // this module's handler with their own cooperative one.
        let interruption = self.recorder.effective_interruption();
        let end = end_state(&business, interruption);
        let report = self.recorder.publish(end);
        if interruption == Some(Interruption::Signal) && self.signals_installed {
            // The report is on disk and its path is printed; restore the default
            // disposition and end by the signal the user sent, so the shell still
            // sees `130` instead of a command status.
            signals::terminate_from_sigint();
        }
        if self.signals_installed {
            signals::restore();
        }
        match (business, report) {
            (Ok(()), Ok(_)) => Ok(()),
            (Ok(()), Err(reason)) => bail!(
                "the command completed but its performance report could not be written: {reason}"
            ),
            // The failure the user must act on is the command's; the report's
            // own failure was already printed by `publish`.
            (Err(error), Ok(_)) | (Err(error), Err(_)) => Err(error),
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if !self.finished {
            // An early return between `start` and `finish` must not leave the
            // sampler thread running or the signal handler installed.
            self.stop_sampler();
            if self.signals_installed {
                signals::restore();
            }
        }
    }
}

/// The end state the report states for a returned business result.
fn end_state(business: &Result<()>, interruption: Option<Interruption>) -> EndState {
    match interruption {
        Some(Interruption::Signal) => EndState {
            reason: EndReason::Interrupted,
            exit_code: None,
            signal: Some("SIGINT"),
        },
        Some(Interruption::Cooperative) => EndState {
            reason: EndReason::Interrupted,
            exit_code: Some(exit_code(business)),
            signal: None,
        },
        None => match business {
            Ok(()) => EndState {
                reason: EndReason::Completed,
                exit_code: Some(0),
                signal: None,
            },
            Err(_) => EndState {
                reason: EndReason::BusinessError,
                exit_code: Some(exit_code(business)),
                signal: None,
            },
        },
    }
}

/// The status `main_entry` will exit with for `business`.
fn exit_code(business: &Result<()>) -> i32 {
    match business {
        Ok(()) => 0,
        Err(error) => {
            if error.downcast_ref::<UsageError>().is_some() {
                output::EXIT_USAGE
            } else {
                output::EXIT_ERROR
            }
        }
    }
}

/// Run `run` with the report capture active, then finalise.
///
/// `run` is the business command. This is the only entry point that installs the
/// hooks and the `SIGINT` handler, so nothing in [`Session::start`] changes
/// process-wide state a test cannot undo.
pub(crate) fn capture<F>(request: Request, run: F) -> Result<()>
where
    F: FnOnce() -> Result<()>,
{
    capture_with(request, run, cpu::available)
}

/// [`capture`] with an injectable CPU probe, used by the both-refused test.
fn capture_with<F, P>(request: Request, run: F, cpu_probe: P) -> Result<()>
where
    F: FnOnce() -> Result<()>,
    P: FnOnce() -> Result<cpu::Capability, String>,
{
    let mut session = Session::start_with(&request, cpu_probe)?;
    session.signals_installed = signals::install();
    let _active = ActiveCapture::install(Arc::clone(&session.recorder));
    let business = run();
    session.finish(business)
}

/// Exit through hapx's own status, writing the active report first.
///
/// `hapx check` owns its exit codes and calls `std::process::exit` directly;
/// routing that through here keeps the report and the checker's documented status
/// from conflicting. A run without capture exits exactly as before.
pub(crate) fn exit_process(code: i32) -> ! {
    if let Some(recorder) = active() {
        let interruption = recorder.effective_interruption();
        let end = match interruption {
            Some(Interruption::Cooperative) => EndState {
                reason: EndReason::Interrupted,
                exit_code: Some(code),
                signal: None,
            },
            Some(Interruption::Signal) => EndState {
                reason: EndReason::Interrupted,
                exit_code: None,
                signal: Some("SIGINT"),
            },
            None => EndState {
                reason: if code == 0 {
                    EndReason::Completed
                } else {
                    EndReason::BusinessError
                },
                exit_code: Some(code),
                signal: None,
            },
        };
        let _ = recorder.publish(end);
        if interruption == Some(Interruption::Signal) {
            signals::terminate_from_sigint();
        }
    }
    std::process::exit(code)
}

/// A stage that is starting, for [`end_stage`].
pub(crate) struct StageStart {
    recorder: Arc<Recorder>,
    index: usize,
}

/// Record the start of a stage, when a capture is active.
pub(crate) fn begin_stage(name: &str) -> Option<StageStart> {
    let recorder = active()?;
    let index = recorder.begin_stage(name);
    Some(StageStart { recorder, index })
}

/// Record the end of a stage started with [`begin_stage`].
pub(crate) fn end_stage(start: Option<StageStart>, succeeded: bool) {
    if let Some(start) = start {
        start.recorder.end_stage(start.index, succeeded);
    }
}

/// An external tool that is starting, for [`end_external`].
pub(crate) struct ExternalStart {
    recorder: Arc<Recorder>,
    index: usize,
}

/// Record the start of one external tool, when a capture is active.
///
/// The recorded name is the tool's **logical** name (`failure_name`) or its
/// program's file name — never its arguments or its full path.
pub(crate) fn begin_external(spec: &CommandSpec) -> Option<ExternalStart> {
    let recorder = active()?;
    let label = external_label(spec);
    let index = recorder.begin_external(&label);
    Some(ExternalStart { recorder, index })
}

/// Record the end of an external tool started with [`begin_external`].
pub(crate) fn end_external(start: Option<ExternalStart>, succeeded: bool) {
    if let Some(start) = start {
        start.recorder.end_external(start.index, succeeded);
    }
}

/// The stable, path-free name one external command is recorded under.
fn external_label(spec: &CommandSpec) -> String {
    if let Some(name) = &spec.failure_name {
        return name.clone();
    }
    spec.program
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "external".to_owned())
}

/// The build target, without a build script.
fn target() -> Target {
    Target {
        arch: std::env::consts::ARCH,
        os: std::env::consts::OS,
        family: std::env::consts::FAMILY,
        triple: target_triple(),
    }
}

/// The conventional target triple when this binary's own `cfg` values pin it.
///
/// The report says `null` rather than guessing for an unusual target: a wrong
/// triple would break a maintainer's symbol lookup, which is worse than an
/// absent one.
fn target_triple() -> Option<String> {
    let arch = std::env::consts::ARCH;
    let os = std::env::consts::OS;
    let env = if cfg!(target_env = "musl") {
        "musl"
    } else if cfg!(target_env = "msvc") {
        "msvc"
    } else if cfg!(target_env = "gnu") {
        "gnu"
    } else {
        ""
    };
    let triple = match (os, cfg!(target_vendor = "apple")) {
        ("macos", true) => format!("{arch}-apple-darwin"),
        ("ios", true) => format!("{arch}-apple-ios"),
        ("linux", _) => format!("{arch}-unknown-linux-{env}"),
        ("windows", _) => format!("{arch}-pc-windows-{env}"),
        ("android", _) => format!("{arch}-linux-android"),
        _ => return None,
    };
    Some(triple)
}

/// The measured binary's identity: its file name and size, never its path.
///
/// # Why the identity is not a content hash
///
/// A content SHA-256 identifies the artifact exactly, and this capture measured
/// what it costs: hashing the 109 MB debug `hapx` took **5.3 s** on the reference
/// host. An opt-in diagnostic flag must not add seconds to every invocation, and
/// a short command would pay them in full. The build identity already answers
/// the question the report exists to answer — which source revision produced
/// this binary, i.e. which symbol archive a maintainer should load — so the
/// report states it, the file name and the size, and says in
/// `binary.content_digest` that a content hash is recorded by the release
/// packaging step rather than computed here.
fn binary_identity() -> Result<BinaryIdentity, String> {
    let executable = std::env::current_exe()
        .map_err(|error| format!("reading the executable path failed: {error}"))?;
    let file_name = executable
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "hapx".to_owned());
    let metadata = fs::metadata(&executable)
        .map_err(|error| format!("reading the executable's metadata failed: {error}"))?;
    Ok(BinaryIdentity {
        file_name,
        size_bytes: metadata.len(),
    })
}
