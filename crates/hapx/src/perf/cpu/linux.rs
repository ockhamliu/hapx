// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Linux thread-level CPU stack sampling.
//!
//! Two backends, probed in this order before the business command runs:
//!
//! 1. **`perf_event_open`** — one `PERF_TYPE_SOFTWARE`/`PERF_COUNT_SW_CPU_CLOCK`
//!    event per thread, `exclude_kernel = 1`, with `PERF_SAMPLE_IP`,
//!    `PERF_SAMPLE_TID`, `PERF_SAMPLE_TIME` and `PERF_SAMPLE_CALLCHAIN`. The
//!    kernel unwinds the user-space chain (through frame pointers) and the
//!    sampler reads the mmap ring. This is the preferred path: it samples only
//!    on-CPU threads and costs the measured process nothing beyond a few
//!    mmap/ioctl calls and ring reads.
//! 2. **Self-signal** — when the kernel or container refuses `perf_event_open`
//!    (`perf_event_paranoid`, missing `CAP_PERFMON`, seccomp), the sampler sends
//!    `SIGRTMIN+2` to each thread that `/proc/self/task/<tid>/stat` reports as
//!    running, with `tgkill(2)`. The `SA_SIGINFO` handler copies the interrupted
//!    program counter, frame pointer and stack pointer from the signal's
//!    `ucontext`; the sampler then walks the frame-pointer chain through
//!    `/proc/self/mem`. This needs no capability and no external tool.
//!
//! Both backends are honest about what they cannot do: the walk is a
//! frame-pointer walk, not DWARF CFI, and modules are resolved from
//! `/proc/self/maps`. If neither backend probes successfully, `cpu` is refused
//! before the business command runs with both reasons, never faked as an empty
//! sample set.
//!
//! # Address convention
//!
//! A frame offset is measured from the image's **load base**: the lowest
//! mapping of that file in `/proc/self/maps`. `preferred_base` is the lowest
//! `PT_LOAD` virtual address read from the ELF header (0 for a PIE, `0x400000`
//! for a conventional non-PIE). Therefore `preferred_base + offset` is the file
//! virtual address a static symbolizer such as `addr2line`/`llvm-symbolizer`
//! wants, and neither value changes under ASLR.
//!
//! # Frame pointers
//!
//! The walk needs `rbp`/`x29` to be a frame pointer. `.cargo/config.toml` keeps
//! frame pointers on Linux builds; without them a stack keeps the interrupted
//! program counter and stops at the first unreadable frame. The report's
//! `deepest_stack`/`truncated_stacks` counters state what was actually captured.
//!
//! # Side effects
//!
//! A CPU capture on this backend claims `SIGRTMIN+2` for the process lifetime
//! after the first probe: the installed handler is a no-op unless a sampling
//! slot is armed, and it is never restored because restoring while a signal is
//! in flight would make the default action terminate the process. The probe and
//! every sample are serialized by one mutex, so concurrent captures (only tests
//! do that) cannot interleave their signal slots.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs::{self, File},
    io,
    os::raw::c_int,
    os::unix::fs::FileExt as _,
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use super::{
    Backend, Capability, Frame, MAX_FRAME_RECORDS, MAX_FRAMES, Module, Stats, ThreadSample, Tick,
};

/// The source phrase for the `perf_event_open` backend.
pub(crate) const PERF_SOURCE: &str = "Linux perf_event_open(PERF_TYPE_SOFTWARE, PERF_COUNT_SW_CPU_CLOCK) per thread with PERF_SAMPLE_CALLCHAIN, user-space IPs only";

/// The source phrase for the self-signal backend.
pub(crate) const SELF_SIGNAL_SOURCE: &str = "Linux tgkill(2) SIGRTMIN+2 self-signal per running thread, interrupted registers from ucontext, frame-pointer walk through /proc/self/mem";

/// What the `perf_event_open` backend can and cannot recover.
pub(crate) const PERF_UNWIND_NOTE: &str = "frame-pointer walk only: the kernel unwinds the user-space callchain at sample time, so stacks stop where a frame pointer is missing or unreadable; inline frames are recovered offline from the matching unstripped build, and no DWARF CFI unwinding is performed at capture time";

/// What the self-signal backend can and cannot recover.
pub(crate) const SELF_SIGNAL_UNWIND_NOTE: &str = "frame-pointer walk only: the interrupted program counter, frame pointer and stack pointer come from the signal ucontext, and the chain is read through /proc/self/mem; stacks stop where a frame pointer is missing or unreadable, inline frames are recovered offline from the matching unstripped build, and no DWARF CFI unwinding is performed at capture time";

/// The authorization statement the manifest prints on Linux.
pub(crate) const AUTHORIZATION_NOTE: &str = "the sampler inspects only its own process: perf_event_open for its own threads and tgkill(2) to its own threads; it never uses ptrace, never requests elevation, never changes a system setting and never runs an external sampler";

/// One sample per thread per sampler interval (20 Hz), matching the macOS
/// backend's one-stack-per-thread-per-tick cadence. A faster period would fill
/// the capture's frame cap in seconds on a multi-threaded run without telling a
/// reader anything the per-tick stack does not: the profile is a sample series,
/// not a complete event trace.
const SAMPLE_PERIOD_NS: u64 = 50 * 1_000_000;

/// How many data pages each perf ring maps (32 KiB with 4 KiB pages).
const PERF_DATA_PAGES: usize = 8;

/// How long one thread may take to deliver its sampling signal.
const SIGNAL_TIMEOUT: Duration = Duration::from_millis(20);

/// A conservative stack window used to reject impossible frame pointers.
const STACK_WINDOW: u64 = 8 * 1024 * 1024;

/// `PERF_EVENT_IOC_ENABLE`: `_IO('$', 0)`.
const PERF_EVENT_IOC_ENABLE: libc::c_ulong = 0x2400;

/// `PERF_EVENT_IOC_DISABLE`: `_IO('$', 1)`.
const PERF_EVENT_IOC_DISABLE: libc::c_ulong = 0x2401;

/// `PERF_FLAG_FD_CLOEXEC`: the event file descriptor is not inherited across
/// `exec`, so a child cannot hold the parent's sampling event open.
const PERF_FLAG_FD_CLOEXEC: c_int = 1 << 3;

/// `PERF_RECORD_SAMPLE` from `linux/perf_event.h`.
const PERF_RECORD_SAMPLE: u32 = 9;

/// `PERF_RECORD_LOST` from `linux/perf_event.h`.
const PERF_RECORD_LOST: u32 = 2;

/// `PERF_TYPE_SOFTWARE`.
const PERF_TYPE_SOFTWARE: u32 = 1;

/// `PERF_SAMPLE_IP | PERF_SAMPLE_TID | PERF_SAMPLE_TIME | PERF_SAMPLE_CALLCHAIN`.
const SAMPLE_TYPE: u64 = 1 | 2 | 4 | 32;

/// The bytes `perf_event_open` writes into the first ring page before `data_head`.
const PERF_DATA_HEAD_OFFSET: usize = 1024;
/// The bytes immediately after `data_head`.
const PERF_DATA_TAIL_OFFSET: usize = 1032;
/// The kernel's `data_offset` field (since Linux 4.1).
const PERF_DATA_OFFSET_FIELD: usize = 1040;
/// The kernel's `data_size` field (since Linux 4.1).
const PERF_DATA_SIZE_FIELD: usize = 1048;

/// The real-time signal a capture claims. `SIGRTMIN`/`SIGRTMIN+1` belong to
/// glibc, so the third slot is the first this module owns.
fn sample_signal() -> c_int {
    libc::SIGRTMIN() + 2
}

/// Probe the platform: prefer `perf_event_open`, fall back to self-signal.
pub(crate) fn available() -> Result<Capability, String> {
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        return Err(format!(
            "CPU stack sampling on Linux is implemented for x86_64 and aarch64 in this release; \
             this build targets {} and no register/ucontext reader exists here",
            std::env::consts::ARCH
        ));
    }
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        let perf_refusal = probe_perf().err();
        if perf_refusal.is_none() {
            return Ok(Capability {
                backend: Backend::PerfEventOpen,
                source: PERF_SOURCE,
                unwind_note: PERF_UNWIND_NOTE,
                authorization: AUTHORIZATION_NOTE,
                fallback_note: None,
            });
        }
        let perf_reason = perf_refusal.unwrap_or_default();
        match probe_self_signal() {
            Ok(()) => Ok(Capability {
                backend: Backend::SelfSignal,
                source: SELF_SIGNAL_SOURCE,
                unwind_note: SELF_SIGNAL_UNWIND_NOTE,
                authorization: AUTHORIZATION_NOTE,
                fallback_note: Some(format!(
                    "perf_event_open was refused ({perf_reason}); the capture uses the \
                     unprivileged self-signal sampler instead, which samples every running thread \
                     but costs one signal delivery per thread per tick"
                )),
            }),
            Err(self_signal_reason) => Err(refusal_message(&perf_reason, &self_signal_reason)),
        }
    }
}

/// The message the plan carries when neither Linux backend is usable.
///
/// Kept as a function so the both-refused contract has one wording, and so a
/// test can assert that both refusal reasons reach the user.
pub(crate) fn refusal_message(perf_reason: &str, self_signal_reason: &str) -> String {
    format!(
        "no Linux CPU stack backend is usable in this environment: perf_event_open: \
         {perf_reason}; self-signal: {self_signal_reason}"
    )
}

/// Can this process open a per-thread CPU-clock event for every thread?
fn probe_perf() -> Result<(), String> {
    let page_size = page_size()?;
    let threads = thread_ids().map_err(|error| format!("list /proc/self/task: {error}"))?;
    if threads.is_empty() {
        return Err("/proc/self/task listed no threads".to_owned());
    }
    let mut opened = 0usize;
    let mut refusals = Vec::new();
    for tid in threads {
        match PerfEvent::open(tid, page_size) {
            Ok(event) => {
                drop(event);
                opened += 1;
            }
            Err(error) => refusals.push(error.describe()),
        }
    }
    if opened > 0 {
        return Ok(());
    }
    let first = refusals
        .into_iter()
        .next()
        .unwrap_or_else(|| "perf_event_open failed without an errno".to_owned());
    Err(format!(
        "{first}{}",
        perf_paranoid_note().unwrap_or_default()
    ))
}

/// The kernel setting that usually explains an `EACCES`/`EPERM` refusal.
fn perf_paranoid_note() -> Option<String> {
    let value = fs::read_to_string("/proc/sys/kernel/perf_event_paranoid").ok()?;
    Some(format!(
        "; /proc/sys/kernel/perf_event_paranoid is {} (unprivileged capture needs a policy that \
         permits it and no seccomp filter rejecting the syscall)",
        value.trim()
    ))
}

/// Can this process install the sampling handler and signal its own thread?
fn probe_self_signal() -> Result<(), String> {
    let mut modules = Modules::new();
    modules
        .refresh()
        .map_err(|error| format!("read /proc/self/maps: {error}"))?;
    if modules.modules.is_empty() {
        return Err("/proc/self/maps listed no file-backed image".to_owned());
    }
    let mem = File::open("/proc/self/mem")
        .map_err(|error| format!("open /proc/self/mem for the frame walk: {error}"))?;
    let marker = 0x5a5a_5a5a_u64;
    let mut read = [0u8; 8];
    mem.read_exact_at(&mut read, &marker as *const u64 as u64)
        .map_err(|error| {
            format!("read this process's own memory through /proc/self/mem: {error}")
        })?;
    install_handler()?;

    // The probe runs on this thread; a blocked sampling signal would time out
    // and be misreported as an unavailable backend, so unblock it for the probe
    // and restore the mask afterwards.
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    let mut previous: libc::sigset_t = unsafe { std::mem::zeroed() };
    // SAFETY: both values are valid `sigset_t` storage; `sigemptyset` and
    // `sigaddset` write only that storage, and `pthread_sigmask` reads `set`.
    unsafe {
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, sample_signal());
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, &mut previous);
    }
    let captured = deliver_sample_signal(current_tid(), SIGNAL_TIMEOUT);
    // SAFETY: `previous` is the mask the kernel wrote above.
    unsafe {
        libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut());
    }
    if captured.is_some() {
        Ok(())
    } else {
        Err(format!(
            "SIGRTMIN+2 was installed but the probe signal to this thread was not delivered within \
             {} ms",
            SIGNAL_TIMEOUT.as_millis()
        ))
    }
}

/// One tick's accumulated output, shared by the per-event drains.
#[derive(Default)]
struct DrainOutput {
    samples: Vec<ThreadSample>,
    stats: Stats,
    dropped_samples: u64,
}

/// What the sampler uses for the rest of the capture.
enum Engine {
    Perf {
        events: BTreeMap<u32, PerfEvent>,
        /// Threads whose event could not be opened, counted once rather than
        /// once per tick.
        failed: BTreeSet<u32>,
    },
    SelfSignal,
}

/// The Linux CPU sampler.
pub(crate) struct Sampler {
    engine: Engine,
    modules: Modules,
    mem: Option<File>,
    page_size: usize,
    recorded_frames: usize,
}

impl Sampler {
    pub(crate) fn new(capability: Capability) -> Result<Self, String> {
        let mut modules = Modules::new();
        modules
            .refresh()
            .map_err(|error| format!("read /proc/self/maps: {error}"))?;
        let mut sampler = Self {
            engine: Engine::SelfSignal,
            modules,
            mem: None,
            page_size: page_size()?,
            recorded_frames: 0,
        };
        match capability.backend {
            Backend::PerfEventOpen => {
                let mut events = BTreeMap::new();
                let failed = BTreeSet::new();
                let mut refusal = None;
                for tid in thread_ids().map_err(|error| format!("list /proc/self/task: {error}"))? {
                    match PerfEvent::open(tid, sampler.page_size) {
                        Ok(event) => {
                            events.insert(tid, event);
                        }
                        Err(error) => {
                            refusal = Some(error.describe());
                        }
                    }
                }
                if events.is_empty() {
                    return Err(format!(
                        "starting the perf_event_open sampler failed: {}",
                        refusal.unwrap_or_else(|| "no thread event could be opened".to_owned())
                    ));
                }
                sampler.engine = Engine::Perf { events, failed };
                Ok(sampler)
            }
            Backend::SelfSignal => {
                install_handler()?;
                sampler.mem = Some(
                    File::open("/proc/self/mem")
                        .map_err(|error| format!("open /proc/self/mem: {error}"))?,
                );
                Ok(sampler)
            }
            other => Err(format!(
                "the Linux CPU sampler cannot use the {:?} backend",
                other
            )),
        }
    }

    /// Sample every thread once.
    ///
    /// `skip_caller` is true from the sampler thread so its own sleeping stack
    /// is not recorded; the opening and closing observations run on the main
    /// thread and pass `false` so that thread is included.
    pub(crate) fn tick(&mut self, elapsed_ms: u64, skip_caller: bool) -> Tick {
        let _ = self
            .modules
            .refresh()
            .map_err(|error| format!("/proc/self/maps became unreadable: {error}"));
        let own_tid = current_tid();
        let threads = match thread_ids() {
            Ok(threads) => threads,
            Err(_) => {
                return Tick {
                    samples: Vec::new(),
                    modules: self.take_changed_modules(),
                    stats: Stats::default(),
                    dropped_samples: 0,
                };
            }
        };
        let mut samples = Vec::new();
        let mut stats = Stats::default();
        let mut dropped_samples = 0u64;

        // Split the borrows: the engine is mutated, the module table and the
        // memory handle are read-only inputs to the walk.
        let modules = &self.modules;
        let recorded_frames = &mut self.recorded_frames;
        match &mut self.engine {
            Engine::Perf { events, failed } => {
                let mut drained = DrainOutput::default();
                for tid in &threads {
                    if (skip_caller && *tid == own_tid) || events.contains_key(tid) {
                        continue;
                    }
                    match PerfEvent::open(*tid, self.page_size) {
                        Ok(event) => {
                            events.insert(*tid, event);
                        }
                        Err(_error) => {
                            if failed.insert(*tid) {
                                drained.stats.thread_state_failures += 1;
                            }
                        }
                    }
                }
                let mut scratch = Vec::new();
                for (tid, event) in events.iter_mut() {
                    if skip_caller && *tid == own_tid {
                        continue;
                    }
                    event.drain(
                        &mut scratch,
                        modules,
                        elapsed_ms,
                        recorded_frames,
                        &mut drained,
                    );
                }
                samples = drained.samples;
                stats = drained.stats;
                dropped_samples = drained.dropped_samples;
                // A thread that exited while its event was open must release
                // the kernel file descriptor and mapping.
                events.retain(|tid, _| threads.contains(tid));
                failed.retain(|tid| threads.contains(tid));
            }
            Engine::SelfSignal => {
                let Some(mem) = self.mem.as_ref() else {
                    return Tick {
                        samples,
                        modules: self.take_changed_modules(),
                        stats,
                        dropped_samples,
                    };
                };
                for tid in &threads {
                    if skip_caller && *tid == own_tid {
                        continue;
                    }
                    if !thread_is_running(*tid) {
                        continue;
                    }
                    let Some((pc, fp, sp)) = deliver_sample_signal(*tid, SIGNAL_TIMEOUT) else {
                        stats.thread_state_failures += 1;
                        continue;
                    };
                    if pc == 0 {
                        continue;
                    }
                    let (frames, truncated, unmapped) =
                        walk_stack(modules, mem, recorded_frames, pc, fp, sp);
                    stats.unmapped_frames += unmapped;
                    if frames.is_empty() {
                        continue;
                    }
                    let depth = frames.len();
                    stats.frames += u64::try_from(depth).unwrap_or(u64::MAX);
                    stats.deepest_stack = stats.deepest_stack.max(depth);
                    if truncated {
                        stats.truncated_stacks += 1;
                    }
                    samples.push(ThreadSample {
                        elapsed_ms,
                        thread_id: u64::from(*tid),
                        frames,
                        truncated,
                    });
                }
            }
        }
        Tick {
            samples,
            modules: self.take_changed_modules(),
            stats,
            dropped_samples,
        }
    }

    /// The module table when it changed since the previous tick.
    fn take_changed_modules(&mut self) -> Vec<Module> {
        if self.modules.changed {
            self.modules.changed = false;
            self.modules.modules.clone()
        } else {
            Vec::new()
        }
    }
}

/// One loaded image and the mappings that belong to it.
struct Modules {
    modules: Vec<Module>,
    /// Absolute path → module index. The path is an internal key only; the
    /// report keeps the file name.
    ids: BTreeMap<String, u32>,
    /// Load base per module (the lowest mapping start).
    bases: Vec<u64>,
    /// Every file-backed mapping, sorted by start.
    entries: Vec<Mapping>,
    changed: bool,
}

struct Mapping {
    start: u64,
    end: u64,
    module: u32,
}

impl Modules {
    fn new() -> Self {
        Self {
            modules: Vec::new(),
            ids: BTreeMap::new(),
            bases: Vec::new(),
            entries: Vec::new(),
            changed: false,
        }
    }

    /// Re-read `/proc/self/maps`, appending images that appeared since the last
    /// call. Existing module indexes never move, so a frame recorded earlier
    /// still names the same image.
    fn refresh(&mut self) -> io::Result<()> {
        let maps = fs::read_to_string("/proc/self/maps")?;
        let mut entries = Vec::new();
        for line in maps.lines() {
            let Some((range, _perms, _offset, _dev, _inode, path)) = split_maps_line(line) else {
                continue;
            };
            if path.is_empty() || path.starts_with('[') {
                continue;
            }
            let Some((start, end)) = parse_range(range) else {
                continue;
            };
            let path = path.strip_suffix(" (deleted)").unwrap_or(path).to_owned();
            let module = match self.ids.get(&path).copied() {
                Some(index) => index,
                None => {
                    let Ok(index) = u32::try_from(self.modules.len()) else {
                        continue;
                    };
                    let file_name = Path::new(&path)
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| format!("image-{index}"));
                    let elf = ElfInfo::read(&path);
                    self.modules.push(Module {
                        file_name,
                        uuid: None,
                        build_id: elf.as_ref().and_then(|elf| elf.build_id.clone()),
                        preferred_base: elf.as_ref().map_or(0, |elf| elf.first_load_vaddr),
                    });
                    self.bases.push(start);
                    self.ids.insert(path, index);
                    self.changed = true;
                    index
                }
            };
            if let Some(base) = self.bases.get_mut(module as usize) {
                *base = (*base).min(start);
            }
            entries.push(Mapping { start, end, module });
        }
        entries.sort_by_key(|entry| entry.start);
        self.entries = entries;
        Ok(())
    }

    /// Resolve one program counter to `(module, offset)`.
    ///
    /// `None` when the address is outside every file-backed mapping
    /// (`[vdso]`, `[vsyscall]`, JIT or anonymous code). A runtime absolute
    /// address is not a module offset: it changes under ASLR, cannot be matched
    /// by a symbol archive, and would silently resolve to garbage. The caller
    /// drops and counts such a frame instead.
    fn frame_for(&self, address: u64) -> Option<Frame> {
        let after = self.entries.partition_point(|entry| entry.start <= address);
        if after > 0 {
            let entry = &self.entries[after - 1];
            if address < entry.end {
                let base = self
                    .bases
                    .get(entry.module as usize)
                    .copied()
                    .unwrap_or(entry.start);
                return Some(Frame {
                    module: entry.module,
                    offset: address.saturating_sub(base),
                });
            }
        }
        None
    }
}

/// The ELF facts a report needs about one image.
struct ElfInfo {
    /// The lowest `PT_LOAD` virtual address.
    first_load_vaddr: u64,
    /// `NT_GNU_BUILD_ID`, lowercase hex.
    build_id: Option<String>,
}

impl ElfInfo {
    fn read(path: &str) -> Option<Self> {
        let file = File::open(path).ok()?;
        let mut header = [0u8; 64];
        file.read_exact_at(&mut header, 0).ok()?;
        if header[0..4] != [0x7f, b'E', b'L', b'F'] || header[4] != 2 || header[5] != 1 {
            return None;
        }
        let program_offset = u64::from_le_bytes(header[32..40].try_into().ok()?);
        let entry_size = usize::from(u16::from_le_bytes(header[54..56].try_into().ok()?));
        let entry_count = usize::from(u16::from_le_bytes(header[56..58].try_into().ok()?));
        if entry_size < 56 || entry_count == 0 || entry_count > 512 {
            return None;
        }
        let mut table = vec![0u8; entry_size.checked_mul(entry_count)?];
        file.read_exact_at(&mut table, program_offset).ok()?;
        let mut first_load = None;
        let mut notes = Vec::new();
        for index in 0..entry_count {
            let entry = &table[index * entry_size..(index + 1) * entry_size];
            let kind = u32::from_le_bytes(entry[0..4].try_into().ok()?);
            let offset = u64::from_le_bytes(entry[8..16].try_into().ok()?);
            let vaddr = u64::from_le_bytes(entry[16..24].try_into().ok()?);
            let size = u64::from_le_bytes(entry[32..40].try_into().ok()?);
            match kind {
                1 => {
                    first_load = Some(first_load.map_or(vaddr, |current: u64| current.min(vaddr)));
                }
                4 if size > 0 && size <= 1024 * 1024 => {
                    notes.push((offset, usize::try_from(size).ok()?));
                }
                _ => {}
            }
        }
        let mut build_id = None;
        for (offset, size) in notes {
            let mut data = vec![0u8; size];
            if file.read_exact_at(&mut data, offset).is_err() {
                continue;
            }
            if let Some(id) = build_id_from_notes(&data) {
                build_id = Some(id);
                break;
            }
        }
        Some(Self {
            first_load_vaddr: first_load.unwrap_or(0),
            build_id,
        })
    }
}

/// Split one `/proc/self/maps` line into its five fixed fields and the path.
///
/// The path is everything after the fifth field, so a file name with spaces is
/// not truncated (the kernel separates the fixed fields with single spaces, but
/// accepting runs of them costs nothing).
fn split_maps_line(line: &str) -> Option<(&str, &str, &str, &str, &str, &str)> {
    let mut rest = line;
    let mut fields = [""; 5];
    for field in &mut fields {
        let trimmed = rest.trim_start();
        let (value, remainder) = trimmed.split_once(' ')?;
        *field = value;
        rest = remainder;
    }
    Some((
        fields[0],
        fields[1],
        fields[2],
        fields[3],
        fields[4],
        rest.trim_start(),
    ))
}

/// Parse a `start-end` mapping range.
fn parse_range(range: &str) -> Option<(u64, u64)> {
    let (start, end) = range.split_once('-')?;
    let start = u64::from_str_radix(start, 16).ok()?;
    let end = u64::from_str_radix(end, 16).ok()?;
    (start < end).then_some((start, end))
}

/// Read the `NT_GNU_BUILD_ID` note out of one `PT_NOTE` segment.
fn build_id_from_notes(mut data: &[u8]) -> Option<String> {
    while data.len() >= 12 {
        let name_size = u32::from_le_bytes(data[0..4].try_into().ok()?) as usize;
        let desc_size = u32::from_le_bytes(data[4..8].try_into().ok()?) as usize;
        let kind = u32::from_le_bytes(data[8..12].try_into().ok()?);
        let name_start = 12usize;
        let name_end = name_start.checked_add(name_size)?;
        let desc_start = align4(name_end)?;
        let desc_end = desc_start.checked_add(desc_size)?;
        if desc_end > data.len() {
            return None;
        }
        if kind == 3 && &data[name_start..name_end] == b"GNU\0" {
            return Some(hex(&data[desc_start..desc_end]));
        }
        data = data.get(align4(desc_end)?..)?;
    }
    None
}

fn align4(value: usize) -> Option<usize> {
    value.checked_add(3).map(|value| value & !3)
}

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// One per-thread `perf_event_open` event and its ring mapping.
struct PerfEvent {
    fd: c_int,
    /// The mapping address, kept as an integer so the sampler stays `Send`.
    base: usize,
    len: usize,
    data_offset: usize,
    data_size: usize,
}

impl PerfEvent {
    fn open(tid: u32, page_size: usize) -> Result<Self, PerfError> {
        let pid = c_int::try_from(tid).map_err(|_| PerfError::new(0, "thread identifier"))?;
        let mut attr = PerfEventAttr::cpu_clock();
        let mut fd: c_int = -1;
        let mut last = PerfError::new(0, "perf_event_open");
        // Kernels older than this binary's headers reject a larger `size` with
        // E2BIG; retrying with the historical sizes keeps the sampler usable
        // without a new dependency or a bindgen step.
        for size in [128usize, 120, 112, 104, 96, 88, 80, 72, 64] {
            attr.size = u32::try_from(size).unwrap_or(128);
            // SAFETY: `attr` is a valid `perf_event_attr` for the selected
            // size and the syscall only reads it; the remaining arguments are
            // the documented constants for a per-thread event.
            let result = unsafe {
                libc::syscall(
                    libc::SYS_perf_event_open,
                    &attr as *const PerfEventAttr,
                    pid,
                    -1 as c_int,
                    -1 as c_int,
                    PERF_FLAG_FD_CLOEXEC as libc::c_ulong,
                )
            };
            if result >= 0 {
                fd = result as c_int;
                break;
            }
            last = PerfError::from_last_os_error("perf_event_open");
            if last.errno != libc::E2BIG {
                break;
            }
        }
        if fd < 0 {
            return Err(last);
        }
        let len = match page_size.checked_mul(1 + PERF_DATA_PAGES) {
            Some(len) => len,
            None => {
                // SAFETY: `fd` is the event this call just opened.
                unsafe {
                    libc::close(fd);
                }
                return Err(PerfError::new(0, "perf ring size"));
            }
        };
        // SAFETY: the mapping request uses the event file descriptor and the
        // documented `PERF_EVENT_MMAP_PAGE` layout; `MAP_FAILED` is checked.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            let error = PerfError::from_last_os_error("mmap(perf ring)");
            // SAFETY: `fd` is the event this call opened.
            unsafe {
                libc::close(fd);
            }
            return Err(error);
        }
        let base = base as usize;
        // SAFETY: the mapping is at least one page and the two fields sit inside
        // the first page; `read_volatile` matches the kernel's single-writer
        // protocol for these values.
        let (data_offset, data_size) = unsafe {
            let data_offset =
                std::ptr::read_volatile((base + PERF_DATA_OFFSET_FIELD) as *const u64) as usize;
            let data_size =
                std::ptr::read_volatile((base + PERF_DATA_SIZE_FIELD) as *const u64) as usize;
            if data_offset > 0 && data_size > 0 && data_offset.saturating_add(data_size) <= len {
                (data_offset, data_size)
            } else {
                (page_size, len - page_size)
            }
        };
        // SAFETY: `fd` names the event just configured, and the command reads
        // no user pointer.
        let enabled = unsafe { libc::ioctl(fd, PERF_EVENT_IOC_ENABLE, 0) };
        if enabled != 0 {
            let error = PerfError::from_last_os_error("PERF_EVENT_IOC_ENABLE");
            // SAFETY: both resources belong to this event.
            unsafe {
                libc::munmap(base as *mut libc::c_void, len);
                libc::close(fd);
            }
            return Err(error);
        }
        Ok(Self {
            fd,
            base,
            len,
            data_offset,
            data_size,
        })
    }

    /// Copy one record out of the ring. The ring wraps, so a record may be
    /// split across the end and the beginning.
    fn copy_record(&self, offset: usize, len: usize, out: &mut Vec<u8>) -> bool {
        let Some(first) = self.data_size.checked_sub(offset) else {
            return false;
        };
        let first = first.min(len);
        let second = len - first;
        out.clear();
        out.extend_from_slice(self.bytes(offset, first));
        if second > 0 {
            out.extend_from_slice(self.bytes(0, second));
        }
        true
    }

    fn bytes(&self, offset: usize, len: usize) -> &[u8] {
        if offset.saturating_add(len) > self.data_size {
            return &[];
        }
        let start = self
            .base
            .saturating_add(self.data_offset)
            .saturating_add(offset);
        // SAFETY: `start..start+len` lies inside the mmap'ed data area, which
        // the kernel updates in place; the returned slice is only read.
        unsafe { std::slice::from_raw_parts(start as *const u8, len) }
    }

    fn data_head(&self) -> u64 {
        // SAFETY: `data_head` lies in the first mapped page.
        unsafe { std::ptr::read_volatile((self.base + PERF_DATA_HEAD_OFFSET) as *const u64) }
    }

    fn data_tail(&self) -> u64 {
        // SAFETY: `data_tail` lies in the first mapped page.
        unsafe { std::ptr::read_volatile((self.base + PERF_DATA_TAIL_OFFSET) as *const u64) }
    }

    fn set_data_tail(&self, tail: u64) {
        // SAFETY: the sampler is the only writer of `data_tail`.
        unsafe {
            std::ptr::write_volatile((self.base + PERF_DATA_TAIL_OFFSET) as *mut u64, tail);
        }
    }

    /// Drain every complete record, decode the samples and advance the tail.
    fn drain(
        &mut self,
        scratch: &mut Vec<u8>,
        modules: &Modules,
        elapsed_ms: u64,
        recorded_frames: &mut usize,
        out: &mut DrainOutput,
    ) {
        // Read `data_head` before the acquire fence and write `data_tail` after
        // the release fence: the kernel's mmap-page protocol requires the
        // consumer's loads to happen after the head read and its tail store to
        // happen after it finished reading the records.
        let head = self.data_head();
        std::sync::atomic::fence(Ordering::Acquire);
        let mut tail = self.data_tail();
        if head < tail || head - tail > self.data_size as u64 {
            // The producer overran the consumer. Everything between `tail` and
            // `head` is no longer guaranteed to be a whole record boundary, so
            // restart at `head` and count the loss instead of decoding garbage.
            if head > tail {
                // `head - tail` is a byte distance, not a sample count; the
                // number of samples lost in an overrun is unknowable from the
                // ring metadata, so it is counted as one overrun event and the
                // sample counter is left to `PERF_RECORD_LOST`.
                out.stats.ring_overruns += 1;
            }
            std::sync::atomic::fence(Ordering::Release);
            self.set_data_tail(head);
            return;
        }
        while tail < head {
            let offset = (tail % self.data_size as u64) as usize;
            if !self.copy_record(offset, 8, scratch) {
                break;
            }
            let kind = u32::from_ne_bytes([scratch[0], scratch[1], scratch[2], scratch[3]]);
            let size = usize::from(u16::from_ne_bytes([scratch[6], scratch[7]]));
            if size < 8 || size > self.data_size {
                break;
            }
            if !self.copy_record(offset, size, scratch) {
                break;
            }
            match kind {
                PERF_RECORD_SAMPLE => {
                    if let Some((tid, ips, truncated)) = decode_sample(scratch) {
                        let mut frames = Vec::with_capacity(ips.len());
                        for ip in ips {
                            if *recorded_frames >= MAX_FRAME_RECORDS {
                                break;
                            }
                            match modules.frame_for(ip) {
                                Some(frame) => {
                                    frames.push(frame);
                                    *recorded_frames += 1;
                                }
                                None => out.stats.unmapped_frames += 1,
                            }
                        }
                        // A sample with no addressable frame is dropped, but the
                        // record itself must still advance `tail`: skipping the
                        // advance would re-read the same record forever.
                        if !frames.is_empty() {
                            let depth = frames.len();
                            out.stats.frames += u64::try_from(depth).unwrap_or(u64::MAX);
                            out.stats.deepest_stack = out.stats.deepest_stack.max(depth);
                            if truncated {
                                out.stats.truncated_stacks += 1;
                            }
                            out.samples.push(ThreadSample {
                                elapsed_ms,
                                thread_id: u64::from(tid),
                                frames,
                                truncated,
                            });
                        }
                    }
                }
                PERF_RECORD_LOST => {
                    if let Some(lost) = decode_lost(scratch) {
                        out.dropped_samples = out.dropped_samples.saturating_add(lost);
                    }
                }
                _ => {}
            }
            tail = tail.saturating_add(size as u64);
        }
        std::sync::atomic::fence(Ordering::Release);
        self.set_data_tail(tail);
    }
}

impl Drop for PerfEvent {
    fn drop(&mut self) {
        // SAFETY: both resources were created by `open` and are released once.
        unsafe {
            libc::ioctl(self.fd, PERF_EVENT_IOC_DISABLE, 0);
            libc::munmap(self.base as *mut libc::c_void, self.len);
            libc::close(self.fd);
        }
    }
}

/// One `perf_event_open` failure, with the stage that failed.
struct PerfError {
    errno: i32,
    stage: &'static str,
}

impl PerfError {
    fn new(errno: i32, stage: &'static str) -> Self {
        Self { errno, stage }
    }

    fn from_last_os_error(stage: &'static str) -> Self {
        Self {
            errno: io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or_default(),
            stage,
        }
    }

    fn describe(&self) -> String {
        let errno = if self.errno == 0 {
            "unknown errno".to_owned()
        } else {
            format!(
                "{} (errno {})",
                io::Error::from_raw_os_error(self.errno),
                self.errno
            )
        };
        format!("{} failed: {errno}", self.stage)
    }
}

/// The `perf_event_attr` layout from `linux/perf_event.h` (128 bytes).
///
/// Only the fields this sampler sets are named; the padding fields keep the
/// offsets the kernel expects. The size is asserted at compile time below.
#[repr(C)]
#[derive(Clone, Copy)]
struct PerfEventAttr {
    kind: u32,
    size: u32,
    config: u64,
    sample_period: u64,
    sample_type: u64,
    read_format: u64,
    flags: u64,
    wakeup_events: u32,
    breakpoint_type: u32,
    config1: u64,
    config2: u64,
    branch_sample_type: u64,
    sample_regs_user: u64,
    sample_stack_user: u32,
    clockid: c_int,
    sample_regs_intr: u64,
    aux_watermark: u32,
    sample_max_stack: u16,
    reserved_a: u16,
    aux_sample_size: u32,
    reserved_b: u32,
    sig_data: u64,
}

impl PerfEventAttr {
    fn cpu_clock() -> Self {
        Self {
            kind: PERF_TYPE_SOFTWARE,
            size: 128,
            config: 0,
            sample_period: SAMPLE_PERIOD_NS,
            sample_type: SAMPLE_TYPE,
            read_format: 0,
            // disabled(1) | exclude_kernel(1<<5) | exclude_hv(1<<6) |
            // exclude_callchain_kernel(1<<21). The last bit is what keeps a
            // user-space-only callchain request from requiring
            // `perf_allow_kernel()` (CAP_PERFMON/CAP_SYS_ADMIN) on stock
            // `perf_event_paranoid=2`; without it the preferred backend is
            // effectively privileged-only. In the UAPI bitfield
            // `exclude_callchain_kernel` is bit 21, `exclude_callchain_user` is
            // bit 22 and `mmap2` is bit 23.
            flags: 1 | (1 << 5) | (1 << 6) | (1 << 21),
            wakeup_events: 0,
            breakpoint_type: 0,
            config1: 0,
            config2: 0,
            branch_sample_type: 0,
            sample_regs_user: 0,
            sample_stack_user: 0,
            clockid: 0,
            sample_regs_intr: 0,
            aux_watermark: 0,
            sample_max_stack: MAX_FRAMES as u16,
            reserved_a: 0,
            aux_sample_size: 0,
            reserved_b: 0,
            sig_data: 0,
        }
    }
}

const _: () = {
    assert!(std::mem::size_of::<PerfEventAttr>() == 128);
    assert!(std::mem::offset_of!(PerfEventAttr, sample_type) == 24);
    assert!(std::mem::offset_of!(PerfEventAttr, flags) == 40);
    assert!(std::mem::offset_of!(PerfEventAttr, sample_max_stack) == 108);
};

/// Decode one `PERF_RECORD_SAMPLE` for the fixed sample_type this module asks
/// for: IP, TID, TIME, CALLCHAIN, in that order.
fn decode_sample(record: &[u8]) -> Option<(u32, Vec<u64>, bool)> {
    if record.len() < 40 {
        return None;
    }
    // The TID follows the sample's PID in the record; the PID itself is not
    // needed, but its fixed width is what puts the TID at offset 20.
    let tid = u32::from_ne_bytes(record[20..24].try_into().ok()?);
    let count = u64::from_ne_bytes(record[32..40].try_into().ok()?);
    let available = (record.len() - 40) / 8;
    let emitted = usize::try_from(count).unwrap_or(usize::MAX).min(available);
    // A user-space chain may start with `PERF_CONTEXT_USER` (a negative
    // marker), so the raw entry count is not the stack depth: truncation is
    // decided after the markers are removed.
    let mut addresses = 0usize;
    let mut ips = Vec::with_capacity(emitted.min(MAX_FRAMES));
    for index in 0..emitted {
        let start = 40 + index * 8;
        let ip = u64::from_ne_bytes(record[start..start + 8].try_into().ok()?);
        if ip >= 0xffff_ffff_ffff_f000 {
            continue;
        }
        addresses += 1;
        if ips.len() < MAX_FRAMES {
            ips.push(ip);
        }
    }
    let truncated = addresses > MAX_FRAMES || count > available as u64;
    Some((tid, ips, truncated))
}

/// Decode one `PERF_RECORD_LOST` payload.
fn decode_lost(record: &[u8]) -> Option<u64> {
    if record.len() < 24 {
        return None;
    }
    Some(u64::from_ne_bytes(record[16..24].try_into().ok()?))
}

/// The threads this process currently has.
fn thread_ids() -> io::Result<Vec<u32>> {
    let mut ids = Vec::new();
    for entry in fs::read_dir("/proc/self/task")? {
        let entry = entry?;
        if let Ok(name) = entry.file_name().into_string()
            && let Ok(tid) = name.parse::<u32>()
        {
            ids.push(tid);
        }
    }
    ids.sort_unstable();
    Ok(ids)
}

/// This thread's kernel identifier.
fn current_tid() -> u32 {
    // SAFETY: `gettid` takes no arguments and returns this thread's TID.
    unsafe { libc::syscall(libc::SYS_gettid) as u32 }
}

/// Whether `/proc` reports this thread as running (not sleeping or blocked).
fn thread_is_running(tid: u32) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/self/task/{tid}/stat")) else {
        return false;
    };
    let Some((_, rest)) = stat.rsplit_once(')') else {
        return false;
    };
    rest.trim_start().starts_with('R')
}

fn page_size() -> Result<usize, String> {
    // SAFETY: `sysconf` is a pure query.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let Ok(size) = usize::try_from(size) else {
        return Err("sysconf(_SC_PAGESIZE) did not return a page size".to_owned());
    };
    if size < 4096 || !size.is_power_of_two() {
        return Err(format!(
            "sysconf(_SC_PAGESIZE) returned an implausible page size of {size} bytes"
        ));
    }
    Ok(size)
}

/// Captured registers, shared by the signal handler and the sampler.
struct SignalSlot {
    armed: AtomicBool,
    done: AtomicBool,
    /// The thread this attempt signalled. A signal blocked on another thread
    /// can be delivered later, after the slot was re-armed for a new target;
    /// the handler compares its own TID with this value so a stale signal can
    /// never be attributed to the wrong stack.
    target: AtomicU64,
    pc: AtomicU64,
    fp: AtomicU64,
    sp: AtomicU64,
}

impl SignalSlot {
    const fn new() -> Self {
        Self {
            armed: AtomicBool::new(false),
            done: AtomicBool::new(false),
            target: AtomicU64::new(0),
            pc: AtomicU64::new(0),
            fp: AtomicU64::new(0),
            sp: AtomicU64::new(0),
        }
    }

    fn reset(&self) {
        self.done.store(false, Ordering::Relaxed);
        self.target.store(0, Ordering::Relaxed);
        self.pc.store(0, Ordering::Relaxed);
        self.fp.store(0, Ordering::Relaxed);
        self.sp.store(0, Ordering::Relaxed);
    }

    fn capture(&self, pc: u64, fp: u64, sp: u64) {
        self.pc.store(pc, Ordering::Relaxed);
        self.fp.store(fp, Ordering::Relaxed);
        self.sp.store(sp, Ordering::Relaxed);
        self.done.store(true, Ordering::Release);
    }

    fn take(&self) -> Option<(u64, u64, u64)> {
        if !self.done.load(Ordering::Acquire) {
            return None;
        }
        Some((
            self.pc.load(Ordering::Relaxed),
            self.fp.load(Ordering::Relaxed),
            self.sp.load(Ordering::Relaxed),
        ))
    }
}

static SLOT: SignalSlot = SignalSlot::new();

/// Serializes signal delivery so two captures (tests) cannot share the slot.
static SIGNAL_LOCK: Mutex<()> = Mutex::new(());

/// Whether this process installed the sampling handler.
static HANDLER_INSTALLED: Mutex<bool> = Mutex::new(false);

/// The `SA_SIGINFO` handler: copy the interrupted registers into [`SLOT`].
///
/// It performs only lock-free atomic stores, so it is safe to run inside a
/// signal handler on any thread.
extern "C" fn on_sample(_signal: c_int, _info: *mut libc::siginfo_t, context: *mut libc::c_void) {
    if !SLOT.armed.load(Ordering::Relaxed) || context.is_null() {
        return;
    }
    // SAFETY: a raw `gettid` syscall takes no pointer and is safe to issue in a
    // signal handler; it is the only way to learn which thread was interrupted.
    let tid = unsafe { libc::syscall(libc::SYS_gettid) as u64 };
    if tid != SLOT.target.load(Ordering::Relaxed) {
        return;
    }
    // SAFETY: with SA_SIGINFO the kernel passes a valid `ucontext_t` for the
    // interrupted thread; the cast only reads it.
    let context = unsafe { &*(context as *const libc::ucontext_t) };
    let (pc, fp, sp) = interrupted_registers(context);
    if pc != 0 {
        SLOT.capture(pc, fp, sp);
    }
}

/// The interrupted `(pc, frame pointer, stack pointer)` for this architecture.
#[cfg(target_arch = "x86_64")]
fn interrupted_registers(context: &libc::ucontext_t) -> (u64, u64, u64) {
    let gregs = &context.uc_mcontext.gregs;
    (
        gregs[libc::REG_RIP as usize] as u64,
        gregs[libc::REG_RBP as usize] as u64,
        gregs[libc::REG_RSP as usize] as u64,
    )
}

#[cfg(target_arch = "aarch64")]
fn interrupted_registers(context: &libc::ucontext_t) -> (u64, u64, u64) {
    (
        context.uc_mcontext.pc,
        context.uc_mcontext.regs[29],
        context.uc_mcontext.sp,
    )
}

/// Install the sampling handler once.
fn install_handler() -> Result<(), String> {
    let mut installed = HANDLER_INSTALLED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if *installed {
        return Ok(());
    }
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = on_sample as *const () as libc::sighandler_t;
    action.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
    // SAFETY: `action` has the signature `sigaction` expects and the handler is
    // async-signal-safe; the third argument is null, so no old action is read.
    let result = unsafe { libc::sigaction(sample_signal(), &action, std::ptr::null_mut()) };
    if result != 0 {
        return Err(format!(
            "installing the SIGRTMIN+2 sampling handler failed: {}",
            io::Error::last_os_error()
        ));
    }
    *installed = true;
    Ok(())
}

/// Send one sampling signal to `tid` and wait for the handler's registers.
fn deliver_sample_signal(tid: u32, timeout: Duration) -> Option<(u64, u64, u64)> {
    let _guard = SIGNAL_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    SLOT.reset();
    SLOT.target.store(u64::from(tid), Ordering::Relaxed);
    SLOT.armed.store(true, Ordering::Release);
    // SAFETY: `tgkill` only signals a thread of this process.
    let sent = unsafe {
        libc::syscall(
            libc::SYS_tgkill,
            libc::getpid(),
            c_int::try_from(tid).ok()?,
            sample_signal(),
        )
    };
    if sent != 0 {
        SLOT.armed.store(false, Ordering::Release);
        return None;
    }
    let deadline = Instant::now() + timeout;
    let mut captured = None;
    while Instant::now() < deadline {
        if let Some(registers) = SLOT.take() {
            captured = Some(registers);
            break;
        }
        std::thread::yield_now();
    }
    SLOT.armed.store(false, Ordering::Release);
    if captured.is_none() {
        // A late delivery would otherwise be recorded against the next target;
        // give it a moment to arrive while the slot is disarmed.
        std::thread::sleep(Duration::from_millis(1));
    }
    captured
}

/// Walk the frame-pointer chain above one interrupted context.
fn walk_stack(
    modules: &Modules,
    mem: &File,
    recorded_frames: &mut usize,
    pc: u64,
    mut fp: u64,
    sp: u64,
) -> (Vec<Frame>, bool, u64) {
    let mut frames = Vec::with_capacity(8);
    let mut truncated = false;
    let mut unmapped_frames = 0u64;
    let mut walked = 0usize;
    let mut pc = pc;
    loop {
        if walked >= MAX_FRAMES || *recorded_frames >= MAX_FRAME_RECORDS {
            truncated = true;
            break;
        }
        walked += 1;
        match modules.frame_for(pc) {
            Some(frame) => {
                frames.push(frame);
                *recorded_frames += 1;
            }
            None => unmapped_frames += 1,
        }
        if !plausible_frame(fp, sp) {
            break;
        }
        let mut record = [0u64; 2];
        if !read_frame_record(mem, fp, &mut record) {
            break;
        }
        let next_fp = record[0];
        let return_address = record[1];
        if return_address == 0 || !plausible_next_frame(fp, next_fp, sp) {
            break;
        }
        pc = return_address;
        fp = next_fp;
    }
    (frames, truncated, unmapped_frames)
}

/// Whether `fp` could be a frame pointer for a stack whose pointer is `sp`.
fn plausible_frame(fp: u64, sp: u64) -> bool {
    fp >= sp.saturating_sub(4096) && fp < sp.saturating_add(STACK_WINDOW) && fp.is_multiple_of(8)
}

/// Whether `next_fp` could be the caller's frame pointer above `fp`.
fn plausible_next_frame(fp: u64, next_fp: u64, sp: u64) -> bool {
    if next_fp <= fp || next_fp - fp > STACK_WINDOW {
        return false;
    }
    plausible_frame(next_fp, sp)
}

/// Read `{previous frame pointer, return address}` through `/proc/self/mem`.
///
/// A bad or unmapped address is an `Err` from `pread`, never a dereference of
/// the foreign stack.
fn read_frame_record(mem: &File, address: u64, out: &mut [u64; 2]) -> bool {
    if address == 0 {
        return false;
    }
    let mut bytes = [0u8; 16];
    if mem.read_exact_at(&mut bytes, address).is_err() {
        return false;
    }
    out[0] = u64::from_ne_bytes(bytes[0..8].try_into().unwrap_or_default());
    out[1] = u64::from_ne_bytes(bytes[8..16].try_into().unwrap_or_default());
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_perf_attribute_matches_the_kernel_abi() {
        let attr = PerfEventAttr::cpu_clock();
        assert_eq!(attr.kind, PERF_TYPE_SOFTWARE);
        assert_eq!(attr.sample_type, SAMPLE_TYPE);
        assert_eq!(attr.sample_max_stack, MAX_FRAMES as u16);
        assert_eq!(attr.flags & 1, 1, "the event starts disabled");
        assert_eq!(attr.flags & (1 << 5), 1 << 5, "kernel samples excluded");
        assert_eq!(
            attr.flags & (1 << 21),
            1 << 21,
            "kernel callchains excluded, so a user-space chain needs no perf_allow_kernel()"
        );
    }

    #[test]
    fn a_maps_line_keeps_a_path_with_spaces() {
        let line = "7f00-7f10 r-xp 00001000 08:01 42 /opt/my tools/libx.so";
        let (range, perms, offset, _dev, inode, path) = split_maps_line(line).expect("a maps line");
        assert_eq!(range, "7f00-7f10");
        assert_eq!(perms, "r-xp");
        assert_eq!(offset, "00001000");
        assert_eq!(inode, "42");
        assert_eq!(path, "/opt/my tools/libx.so");
        let (start, end) = parse_range(range).expect("a range");
        assert_eq!((start, end), (0x7f00, 0x7f10));
    }

    #[test]
    fn a_malformed_maps_line_is_rejected() {
        assert!(split_maps_line("not a maps line").is_none());
        assert!(parse_range("7f10-7f00").is_none());
        assert!(parse_range("nonsense").is_none());
    }

    #[test]
    fn a_gnu_build_id_note_is_extracted() {
        let build_id = [0x01, 0x23, 0x45, 0x67, 0x89, 0xab];
        let mut note = Vec::new();
        note.extend_from_slice(&4u32.to_le_bytes()); // namesz
        note.extend_from_slice(&(build_id.len() as u32).to_le_bytes());
        note.extend_from_slice(&3u32.to_le_bytes()); // NT_GNU_BUILD_ID
        note.extend_from_slice(b"GNU\0");
        note.extend_from_slice(&build_id);
        note.resize(align4(note.len()).unwrap(), 0);
        assert_eq!(build_id_from_notes(&note).as_deref(), Some("0123456789ab"));
    }

    #[test]
    fn a_note_without_a_build_id_is_ignored() {
        let mut note = Vec::new();
        note.extend_from_slice(&4u32.to_le_bytes());
        note.extend_from_slice(&4u32.to_le_bytes());
        note.extend_from_slice(&1u32.to_le_bytes()); // not NT_GNU_BUILD_ID
        note.extend_from_slice(b"GNU\0");
        note.extend_from_slice(b"abcd");
        assert!(build_id_from_notes(&note).is_none());
    }

    /// Build one `PERF_RECORD_SAMPLE` in the layout this module requests.
    fn sample_record(tid: u32, ips: &[u64]) -> Vec<u8> {
        let size = 40 + ips.len() * 8;
        let mut record = vec![0u8; size];
        record[0..4].copy_from_slice(&PERF_RECORD_SAMPLE.to_ne_bytes());
        record[6..8].copy_from_slice(&(size as u16).to_ne_bytes());
        record[16..20].copy_from_slice(&1u32.to_ne_bytes()); // pid
        record[20..24].copy_from_slice(&tid.to_ne_bytes());
        record[32..40].copy_from_slice(&(ips.len() as u64).to_ne_bytes());
        for (index, ip) in ips.iter().enumerate() {
            record[40 + index * 8..48 + index * 8].copy_from_slice(&ip.to_ne_bytes());
        }
        record
    }

    #[test]
    fn a_perf_sample_record_is_decoded() {
        let record = sample_record(4321, &[0x1000, 0x2000, 0x3000]);
        let (tid, ips, truncated) = decode_sample(&record).expect("a sample record");
        assert_eq!(tid, 4321);
        assert_eq!(ips, [0x1000, 0x2000, 0x3000]);
        assert!(!truncated);
    }

    #[test]
    fn a_context_marker_is_not_a_frame() {
        let record = sample_record(7, &[u64::MAX - 511, 0x4000]);
        let (_, ips, _) = decode_sample(&record).expect("a sample record");
        assert_eq!(ips, [0x4000]);
    }

    #[test]
    fn a_context_marker_does_not_count_as_truncation() {
        let mut ips = vec![u64::MAX - 511];
        ips.extend((0..MAX_FRAMES as u64).map(|index| 0x1000 + index * 8));
        let record = sample_record(7, &ips);
        let (_, decoded, truncated) = decode_sample(&record).expect("a sample record");
        assert_eq!(decoded.len(), MAX_FRAMES);
        assert!(
            !truncated,
            "a PERF_CONTEXT_USER marker is not an address and must not trip the depth cap"
        );
    }

    #[test]
    fn a_record_truncated_to_the_frame_cap_is_flagged() {
        let ips = (0..MAX_FRAMES as u64 + 4)
            .map(|index| 0x1000 + index * 8)
            .collect::<Vec<_>>();
        let record = sample_record(9, &ips);
        let (_, decoded, truncated) = decode_sample(&record).expect("a sample record");
        assert_eq!(decoded.len(), MAX_FRAMES);
        assert!(truncated);
    }

    #[test]
    fn a_lost_record_carries_its_count() {
        let mut record = vec![0u8; 24];
        record[0..4].copy_from_slice(&PERF_RECORD_LOST.to_ne_bytes());
        record[6..8].copy_from_slice(&24u16.to_ne_bytes());
        record[16..24].copy_from_slice(&17u64.to_ne_bytes());
        assert_eq!(decode_lost(&record), Some(17));
        assert_eq!(decode_lost(&record[..16]), None);
    }

    #[test]
    fn frame_validity_rejects_impossible_pointers() {
        assert!(plausible_frame(0x1000, 0x800));
        assert!(!plausible_frame(0x1001, 0x1000), "unaligned");
        assert!(!plausible_frame(0x1000, 0x3000), "below the stack window");
        assert!(plausible_next_frame(0x1000, 0x1010, 0x800));
        assert!(!plausible_next_frame(0x1000, 0x1000, 0x800), "must move up");
    }

    #[test]
    fn a_frame_outside_every_file_mapping_is_dropped() {
        let mut modules = Modules::new();
        modules.entries = vec![Mapping {
            start: 0x1000,
            end: 0x2000,
            module: 0,
        }];
        modules.modules.push(Module {
            file_name: "hapx".to_owned(),
            uuid: None,
            build_id: Some("aa".to_owned()),
            preferred_base: 0,
        });
        modules.bases.push(0x1000);
        assert_eq!(
            modules.frame_for(0x1800),
            Some(Frame {
                module: 0,
                offset: 0x800,
            })
        );
        assert!(
            modules.frame_for(0x2000).is_none(),
            "past the mapping is not module 0 with a runtime address"
        );
        assert!(
            modules.frame_for(0x800).is_none(),
            "before the mapping is not a frame offset"
        );
        assert!(
            modules
                .frame_for(u64::from_ne_bytes([0x40, 0, 0, 0, 0, 0, 0, 0]))
                .is_none(),
            "a raw absolute address never becomes an offset"
        );
    }

    #[test]
    fn a_both_refused_message_names_both_backends_and_reasons() {
        let text = refusal_message("perf denied (EPERM)", "signal delivery blocked");
        assert!(
            text.contains("no Linux CPU stack backend is usable"),
            "{text}"
        );
        assert!(
            text.contains("perf_event_open: perf denied (EPERM)"),
            "{text}"
        );
        assert!(
            text.contains("self-signal: signal delivery blocked"),
            "{text}"
        );
    }

    /// The real probe must agree with itself and report its chosen backend.
    #[test]
    fn the_capability_probe_chooses_a_backend_or_refuses() {
        match available() {
            Ok(capability) => {
                assert!(matches!(
                    capability.backend,
                    Backend::PerfEventOpen | Backend::SelfSignal
                ));
                assert!(!capability.source.is_empty());
                if capability.backend == Backend::SelfSignal {
                    assert!(capability.fallback_note.is_some());
                }
            }
            Err(reason) => assert!(!reason.is_empty(), "a refusal carries its reason"),
        }
    }
}
