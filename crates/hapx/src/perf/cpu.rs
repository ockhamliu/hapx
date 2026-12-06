// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Thread-level CPU stack sampling.
//!
//! # What it is, and what it is not
//!
//! Every sample walks the **calling process's own threads**. On macOS
//! `task_threads` gives the thread ports, `thread_get_state` gives each thread's
//! program counter and frame pointer, and the frame-pointer chain is walked with
//! `vm_read_overwrite` on the same task port. On Linux the sampler either opens
//! one `perf_event_open` event per thread with `PERF_SAMPLE_CALLCHAIN`, or — when
//! the kernel or container refuses that syscall — delivers a real-time signal to
//! each running thread with `tgkill` and reads the interrupted registers from
//! the signal's `ucontext`. Nothing here attaches to another process, calls
//! `task_for_pid`, uses `ptrace`, asks for `sudo`, downloads a program or runs a
//! system sampler. The process measures itself, so the permission a capture
//! needs is the permission the process already has over its own threads.
//!
//! The unwinder is a **frame-pointer walk** on both platforms, not DWARF CFI.
//! Code compiled without frame pointers therefore yields short stacks; the
//! report counts the frames it actually captured and the stacks it truncated
//! instead of implying depth that was never observed. The Linux build keeps
//! frame pointers (`.cargo/config.toml`) so the shipped artifact produces usable
//! stacks; the measured size and runtime cost is recorded in
//! `docs/commands.md`. Inline frames are not recovered here — that is the
//! offline symbolizer's job.
//!
//! # Addresses
//!
//! A frame stores `(module index, offset)`. On macOS the offset is measured from
//! the image's runtime Mach-O header and the archived dSYM is looked up by the
//! module UUID; on Linux it is measured from the image's load base (the lowest
//! mapping of the file) and the ELF build-id names the image. Both survive ASLR
//! for frames inside a known image. A Linux PC outside every file-backed mapping
//! is dropped and counted; macOS keeps such a PC as module 0 with its raw
//! address, which is not a load-base offset and cannot be resolved by a symbol
//! archive. Module paths are reduced to file names.
//!
//! # Platforms
//!
//! macOS and Linux have backends. Other platforms report `cpu` as unsupported
//! with a reason before the business command runs; they never fabricate empty
//! samples.

/// The most thread samples one capture keeps. Past the cap the sample is
/// dropped and counted, and the run continues.
pub(crate) const MAX_SAMPLES: usize = 72_000;

/// The most frames kept for one thread's stack.
pub(crate) const MAX_FRAMES: usize = 32;

/// The most frame records one capture keeps across all threads and samples.
/// Bounds the archive on a long run instead of growing without limit.
pub(crate) const MAX_FRAME_RECORDS: usize = 200_000;

/// One observed position in code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Frame {
    /// Index into [`Tick::modules`].
    pub(crate) module: u32,
    /// Byte offset from the module's load base: the runtime Mach-O header on
    /// macOS, the image's lowest mapping on Linux.
    pub(crate) offset: u64,
}

/// One thread's stack at one instant.
#[derive(Clone, Debug)]
pub(crate) struct ThreadSample {
    pub(crate) elapsed_ms: u64,
    /// The kernel's thread identifier (`thread_info(THREAD_IDENTIFIER_INFO)` on
    /// macOS, the Linux TID).
    pub(crate) thread_id: u64,
    pub(crate) frames: Vec<Frame>,
    /// The walk stopped at [`MAX_FRAMES`] or at the capture's record cap.
    pub(crate) truncated: bool,
}

/// One loaded image, as the report names it.
#[derive(Clone, Debug)]
pub(crate) struct Module {
    /// The image's file name only, never its path.
    pub(crate) file_name: String,
    /// The Mach-O `LC_UUID` a dSYM is matched by; `None` on Linux.
    pub(crate) uuid: Option<String>,
    /// The ELF `NT_GNU_BUILD_ID` on Linux; `None` on macOS.
    pub(crate) build_id: Option<String>,
    /// The image's link-time base (`atos --offset` on macOS; on Linux the
    /// lowest `PT_LOAD` virtual address, so `preferred_base + offset` is the
    /// file virtual address a static symbolizer wants).
    pub(crate) preferred_base: u64,
}

/// How the sampler performed, as the manifest states it.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Stats {
    /// Threads whose register state could not be read.
    pub(crate) thread_state_failures: u64,
    /// Stacks that stopped at the depth or record cap.
    pub(crate) truncated_stacks: u64,
    /// Frame records kept.
    pub(crate) frames: u64,
    /// Linux only: program counters outside every file-backed mapping
    /// (`[vdso]`, JIT or anonymous code), dropped instead of storing a runtime
    /// absolute address. macOS keeps such a PC as module 0 with its raw address,
    /// so this counter is always zero there.
    pub(crate) unmapped_frames: u64,
    /// Ring overruns where the number of lost samples is unknown.
    pub(crate) ring_overruns: u64,
    /// The deepest stack the capture observed.
    pub(crate) deepest_stack: usize,
}

/// What one sampling tick produced.
pub(crate) struct Tick {
    pub(crate) samples: Vec<ThreadSample>,
    /// The module table when it changed since the previous tick; an empty list
    /// means "unchanged" and the recorder keeps the table it already has.
    pub(crate) modules: Vec<Module>,
    pub(crate) stats: Stats,
    /// Samples the backend itself reported as lost (a `PERF_RECORD_LOST`).
    pub(crate) dropped_samples: u64,
}

/// Which platform backend a capture will use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Backend {
    /// macOS `task_threads` + `thread_get_state`.
    #[cfg_attr(
        not(target_os = "macos"),
        expect(dead_code, reason = "this backend is constructed only on macOS")
    )]
    MachTaskPorts,
    /// Linux `perf_event_open` with `PERF_SAMPLE_CALLCHAIN`.
    #[cfg_attr(
        not(target_os = "linux"),
        expect(dead_code, reason = "this backend is constructed only on Linux")
    )]
    PerfEventOpen,
    /// Linux `tgkill` + `SIGRTMIN` + `ucontext` frame walk.
    #[cfg_attr(
        not(target_os = "linux"),
        expect(dead_code, reason = "this backend is constructed only on Linux")
    )]
    SelfSignal,
}

impl Backend {
    /// The stable identifier the manifest prints.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::MachTaskPorts => "mach-task-ports",
            Self::PerfEventOpen => "perf_event_open",
            Self::SelfSignal => "self-signal",
        }
    }
}

/// What the capability probe observed, including how it got there.
#[derive(Clone, Debug)]
pub(crate) struct Capability {
    pub(crate) backend: Backend,
    /// The manifest's `capture.cpu.source` phrase.
    pub(crate) source: &'static str,
    /// The manifest's `capture.cpu.unwind_note`.
    pub(crate) unwind_note: &'static str,
    /// The manifest's `capture.cpu.authorization`.
    pub(crate) authorization: &'static str,
    /// Set when a preferred backend was refused and a fallback is in use, so a
    /// reader can tell an unprivileged fallback from the preferred path.
    pub(crate) fallback_note: Option<String>,
}

/// The macOS source phrase the manifest prints.
#[cfg(target_os = "macos")]
pub(crate) const SOURCE: &str =
    "mach task_threads + thread_get_state on the calling process, frame-pointer unwind";

/// The macOS manifest statement of what the backend can and cannot recover.
#[cfg(target_os = "macos")]
pub(crate) const UNWIND_NOTE: &str = "frame-pointer walk only: stacks stop where a frame pointer is missing or unreadable, inline frames are recovered offline from the archived dSYM, and no DWARF CFI unwinding is performed at capture time";

/// The authorization statement the manifest prints on macOS.
#[cfg(target_os = "macos")]
pub(crate) const AUTHORIZATION_NOTE: &str = "the sampler inspects only its own task with mach_task_self(); it never calls task_for_pid, never requests elevation and never runs an external sampler";

#[cfg(target_os = "macos")]
pub(crate) use imp::{Sampler, available};

#[cfg(target_os = "linux")]
pub(crate) mod linux;

#[cfg(target_os = "linux")]
pub(crate) use linux::{Sampler, available};

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) use stub::{Sampler, available};

/// The reason a platform without a backend reports. Kept next to the stub so
/// the manifest and the refusal message cannot drift apart.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod stub {
    /// The honest reason this platform's `cpu` is unsupported. Shared by the
    /// probe and the (never constructed) sampler so the two cannot drift.
    pub(crate) fn platform_reason() -> String {
        format!(
            "CPU stack sampling is implemented for macOS and Linux in this release; this build \
             targets {} and no thread-level sampler exists here, so no CPU sample is fabricated \
             (memory capture may still be available; use --perf-record=memory)",
            std::env::consts::OS
        )
    }

    /// Probe result on a platform with no CPU backend.
    pub(crate) fn available() -> Result<super::Capability, String> {
        Err(platform_reason())
    }

    /// Never constructed: a plan only builds a [`super::Sampler`] when
    /// [`available`] succeeded.
    pub(crate) struct Sampler;

    impl Sampler {
        pub(crate) fn new(_capability: super::Capability) -> Result<Self, String> {
            Err(platform_reason())
        }

        pub(crate) fn tick(&mut self, _elapsed_ms: u64, _skip_caller: bool) -> super::Tick {
            super::Tick {
                samples: Vec::new(),
                modules: Vec::new(),
                stats: super::Stats::default(),
                dropped_samples: 0,
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::{
        ffi::CStr,
        os::raw::{c_char, c_int},
    };

    use libc::{kern_return_t, mach_port_t, thread_info, vm_deallocate};

    use super::{
        AUTHORIZATION_NOTE, Backend, Capability, Frame, MAX_FRAME_RECORDS, MAX_FRAMES, Module,
        SOURCE, Stats, ThreadSample, Tick, UNWIND_NOTE,
    };

    const KERN_SUCCESS: kern_return_t = 0;
    const THREAD_IDENTIFIER_INFO: u32 = 4;
    /// `THREAD_STATE64` is 6 on arm64 and 4 on x86_64 (mach/thread_status.h).
    #[cfg(target_arch = "aarch64")]
    const THREAD_STATE64: u32 = 6;
    #[cfg(target_arch = "x86_64")]
    const THREAD_STATE64: u32 = 4;

    const LC_UUID: u32 = 0x1b;

    /// A conservative upper bound for one thread's stack address range, used
    /// only to reject impossible frame pointers.
    const STACK_LIMIT: u64 = 64 * 1024 * 1024;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct ThreadIdentifierInfo {
        thread_id: u64,
        thread_handle: u64,
        dispatch_qaddr: u64,
    }

    #[cfg(target_arch = "aarch64")]
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct ThreadState64 {
        x: [u64; 29],
        fp: u64,
        lr: u64,
        sp: u64,
        pc: u64,
        cpsr: u32,
        pad: u32,
    }

    #[cfg(target_arch = "x86_64")]
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct ThreadState64 {
        rax: u64,
        rbx: u64,
        rcx: u64,
        rdx: u64,
        rdi: u64,
        rsi: u64,
        rbp: u64,
        rsp: u64,
        r8: u64,
        r9: u64,
        r10: u64,
        r11: u64,
        r12: u64,
        r13: u64,
        r14: u64,
        r15: u64,
        rip: u64,
        rflags: u64,
        cs: u64,
        fs: u64,
        gs: u64,
    }

    #[repr(C)]
    struct MachHeader64 {
        magic: u32,
        cputype: c_int,
        cpusubtype: c_int,
        filetype: u32,
        ncmds: u32,
        sizeofcmds: u32,
        flags: u32,
        reserved: u32,
    }

    #[repr(C)]
    struct LoadCommand {
        cmd: u32,
        cmdsize: u32,
    }

    #[repr(C)]
    struct UuidCommand {
        cmd: u32,
        cmdsize: u32,
        uuid: [u8; 16],
    }

    unsafe extern "C" {
        fn thread_get_state(
            thread: mach_port_t,
            flavor: u32,
            state: *mut u32,
            count: *mut u32,
        ) -> kern_return_t;
        fn vm_read_overwrite(
            target_task: mach_port_t,
            address: usize,
            size: usize,
            data: usize,
            out_size: *mut usize,
        ) -> kern_return_t;
        fn _dyld_image_count() -> u32;
        fn _dyld_get_image_header(index: u32) -> *const MachHeader64;
        fn _dyld_get_image_vmaddr_slide(index: u32) -> isize;
        fn _dyld_get_image_name(index: u32) -> *const c_char;
        fn mach_port_deallocate(task: mach_port_t, name: mach_port_t) -> kern_return_t;
        #[cfg(test)]
        fn mach_port_get_refs(
            task: mach_port_t,
            name: mach_port_t,
            right: u32,
            refs: *mut u32,
        ) -> kern_return_t;
        // libSystem's own accessors. Declared here because the `libc` wrapper is
        // deprecated in favour of an external crate this module does not need.
        fn mach_task_self() -> mach_port_t;
        fn mach_thread_self() -> mach_port_t;
    }

    /// Probe: can this process enumerate and read its own threads?
    pub(crate) fn available() -> Result<Capability, String> {
        let mut threads: *mut mach_port_t = std::ptr::null_mut();
        let mut count: u32 = 0;
        let result = unsafe { libc::task_threads(mach_task_self(), &mut threads, &mut count) };
        if result != KERN_SUCCESS {
            return Err(format!(
                "reading this process's thread list with task_threads failed (kern_return {result}); \
                 the process cannot inspect its own task here"
            ));
        }
        let state_ok = if count == 0 || threads.is_null() {
            false
        } else {
            let mut state = ThreadState64::default();
            let mut state_count = state_count();
            let result = unsafe {
                thread_get_state(
                    *threads,
                    THREAD_STATE64,
                    (&mut state as *mut ThreadState64).cast::<u32>(),
                    &mut state_count,
                )
            };
            result == KERN_SUCCESS
        };
        unsafe {
            release_thread_ports(mach_task_self(), threads, count);
        }
        if state_ok {
            Ok(Capability {
                backend: Backend::MachTaskPorts,
                source: SOURCE,
                unwind_note: UNWIND_NOTE,
                authorization: AUTHORIZATION_NOTE,
                fallback_note: None,
            })
        } else {
            Err(
                "thread_get_state could not read this process's own thread registers; no CPU \
                 stack can be captured on this host"
                    .to_owned(),
            )
        }
    }

    fn state_count() -> u32 {
        u32::try_from(std::mem::size_of::<ThreadState64>() / std::mem::size_of::<u32>())
            .unwrap_or(0)
    }

    /// The send right `task_threads` inserts for every returned thread port.
    #[cfg(test)]
    const MACH_PORT_RIGHT_SEND: u32 = 0;

    /// Release one `task_threads` result: every thread send right, then the
    /// array. Without the per-port deallocation each call adds a user reference
    /// to every thread and a long LSP run grows the port space without bound
    /// (measured: +1 per thread per call).
    unsafe fn release_thread_ports(task: mach_port_t, threads: *mut mach_port_t, count: u32) {
        if threads.is_null() || count == 0 {
            return;
        }
        for index in 0..count {
            let port = unsafe { *threads.add(index as usize) };
            if port != 0 {
                unsafe {
                    mach_port_deallocate(task, port);
                }
            }
        }
        let size = usize::try_from(count).unwrap_or(0) * std::mem::size_of::<mach_port_t>();
        unsafe {
            vm_deallocate(task, threads as usize, size);
        }
    }

    /// Test-only: how many send references this task holds across its thread
    /// ports. A leak shows up here as growth that tracks the tick count.
    #[cfg(test)]
    fn thread_port_send_refs() -> u32 {
        let task = unsafe { mach_task_self() };
        let mut threads: *mut mach_port_t = std::ptr::null_mut();
        let mut count: u32 = 0;
        let result = unsafe { libc::task_threads(task, &mut threads, &mut count) };
        if result != KERN_SUCCESS || threads.is_null() {
            return 0;
        }
        let mut total = 0u32;
        for index in 0..count {
            let port = unsafe { *threads.add(index as usize) };
            let mut refs = 0u32;
            let result = unsafe { mach_port_get_refs(task, port, MACH_PORT_RIGHT_SEND, &mut refs) };
            if result == KERN_SUCCESS {
                total = total.saturating_add(refs);
            }
        }
        unsafe {
            release_thread_ports(task, threads, count);
        }
        total
    }

    /// One thread's registers, in the walk's own vocabulary.
    struct Registers {
        pc: u64,
        fp: u64,
        sp: u64,
    }

    /// Read one thread's registers.
    ///
    /// The thread is not suspended. `thread_get_state` returns a coherent
    /// register snapshot, and the frame walk validates every pointer it follows,
    /// so a racing thread can shorten a stack but cannot make the sampler read
    /// outside the task.
    fn registers(thread: mach_port_t) -> Option<Registers> {
        let mut state = ThreadState64::default();
        let mut count = state_count();
        let result = unsafe {
            thread_get_state(
                thread,
                THREAD_STATE64,
                (&mut state as *mut ThreadState64).cast::<u32>(),
                &mut count,
            )
        };
        if result != KERN_SUCCESS {
            return None;
        }
        #[cfg(target_arch = "aarch64")]
        {
            Some(Registers {
                pc: state.pc,
                fp: state.fp,
                sp: state.sp,
            })
        }
        #[cfg(target_arch = "x86_64")]
        {
            Some(Registers {
                pc: state.rip,
                fp: state.rbp,
                sp: state.rsp,
            })
        }
    }

    fn thread_identifier(thread: mach_port_t) -> Option<u64> {
        let mut info = ThreadIdentifierInfo::default();
        let mut count =
            u32::try_from(std::mem::size_of::<ThreadIdentifierInfo>() / std::mem::size_of::<u32>())
                .ok()?;
        let result = unsafe {
            thread_info(
                thread,
                THREAD_IDENTIFIER_INFO,
                (&mut info as *mut ThreadIdentifierInfo).cast::<i32>(),
                &mut count,
            )
        };
        (result == KERN_SUCCESS).then_some(info.thread_id)
    }

    /// One module table plus the sorted lookup the sampler walks.
    pub(crate) struct Sampler {
        modules: Vec<Module>,
        /// Runtime header address per module, parallel to `modules`.
        headers: Vec<u64>,
        /// Frames kept so far, used to honour [`MAX_FRAME_RECORDS`].
        recorded_frames: usize,
        tick_index: u64,
        /// The dyld image count the table was built from, used to notice a load.
        last_image_count: u32,
    }

    impl Sampler {
        pub(crate) fn new(_capability: Capability) -> Result<Self, String> {
            let mut sampler = Self {
                modules: Vec::new(),
                headers: Vec::new(),
                recorded_frames: 0,
                tick_index: 0,
                last_image_count: 0,
            };
            sampler.refresh_modules();
            Ok(sampler)
        }

        /// Re-enumerate loaded images, keeping earlier indexes stable.
        ///
        /// dyld only appends images during a run, so appending new ones here is
        /// enough and a frame's module index never shifts.
        fn refresh_modules(&mut self) {
            let count = unsafe { _dyld_image_count() };
            self.last_image_count = count;
            for index in 0..count {
                let header = unsafe { _dyld_get_image_header(index) };
                if header.is_null() {
                    continue;
                }
                let header_addr = header as u64;
                if self.headers.contains(&header_addr) {
                    continue;
                }
                let slide = unsafe { _dyld_get_image_vmaddr_slide(index) };
                let preferred_base = (header_addr as i64).wrapping_sub(slide as i64) as u64;
                let path = unsafe { _dyld_get_image_name(index) };
                let file_name = if path.is_null() {
                    format!("image-{index}")
                } else {
                    unsafe { CStr::from_ptr(path) }
                        .to_str()
                        .ok()
                        .and_then(|path| {
                            std::path::Path::new(path)
                                .file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                        })
                        .unwrap_or_else(|| format!("image-{index}"))
                };
                let uuid = unsafe { uuid_of(header) };
                self.headers.push(header_addr);
                self.modules.push(Module {
                    file_name,
                    uuid,
                    build_id: None,
                    preferred_base,
                });
            }
        }

        /// Sample every thread once.
        ///
        /// `skip_caller` is true when the sampler thread itself is calling: its
        /// own sleeping stack is not the program's profile. The opening and
        /// closing observations run on the main thread and must include it.
        pub(crate) fn tick(&mut self, elapsed_ms: u64, skip_caller: bool) -> Tick {
            self.tick_index += 1;
            // A newly loaded image changes dyld's count immediately; refresh on
            // that change (and every 100 ticks as a floor) so a PC in the new
            // image is never attributed to the previous image's UUID/offset.
            let image_count = unsafe { _dyld_image_count() };
            if image_count != self.last_image_count || self.tick_index % 100 == 1 {
                self.refresh_modules();
            }
            let own_thread = if skip_caller {
                let own_port = unsafe { mach_thread_self() };
                let identifier = thread_identifier(own_port);
                unsafe {
                    mach_port_deallocate(mach_task_self(), own_port);
                }
                identifier
            } else {
                None
            };
            let mut samples = Vec::new();
            let mut stats = Stats::default();
            let mut threads: *mut mach_port_t = std::ptr::null_mut();
            let mut count: u32 = 0;
            let result = unsafe { libc::task_threads(mach_task_self(), &mut threads, &mut count) };
            if result != KERN_SUCCESS || threads.is_null() {
                return Tick {
                    samples,
                    modules: self.modules.clone(),
                    stats,
                    dropped_samples: 0,
                };
            }
            for index in 0..count {
                let thread = unsafe { *threads.add(index as usize) };
                let Some(id) = thread_identifier(thread) else {
                    stats.thread_state_failures += 1;
                    continue;
                };
                if Some(id) == own_thread {
                    continue;
                }
                let Some(registers) = registers(thread) else {
                    stats.thread_state_failures += 1;
                    continue;
                };
                if registers.pc == 0 {
                    continue;
                }
                let mut frames = Vec::with_capacity(8);
                let mut truncated = false;
                let mut pc = registers.pc;
                let mut fp = registers.fp;
                let sp = registers.sp;
                loop {
                    if frames.len() >= MAX_FRAMES {
                        truncated = true;
                        break;
                    }
                    if self.recorded_frames >= MAX_FRAME_RECORDS {
                        truncated = true;
                        break;
                    }
                    frames.push(self.frame_for(pc));
                    self.recorded_frames += 1;
                    // The frame record holds `{previous fp, return address}`.
                    let mut record = [0u64; 2];
                    if !read_memory(fp, &mut record) {
                        break;
                    }
                    let next_fp = record[0];
                    let return_address = record[1];
                    if return_address == 0 {
                        break;
                    }
                    if !plausible_frame(fp, next_fp, sp) {
                        break;
                    }
                    pc = return_address;
                    fp = next_fp;
                }
                let depth = frames.len();
                stats.frames += u64::try_from(depth).unwrap_or(u64::MAX);
                stats.deepest_stack = stats.deepest_stack.max(depth);
                if truncated {
                    stats.truncated_stacks += 1;
                }
                samples.push(ThreadSample {
                    elapsed_ms,
                    thread_id: id,
                    frames,
                    truncated,
                });
            }
            unsafe {
                release_thread_ports(mach_task_self(), threads, count);
            }
            Tick {
                samples,
                modules: self.modules.clone(),
                stats,
                dropped_samples: 0,
            }
        }

        /// Resolve one program counter to `(module, offset)`.
        ///
        /// The lookup is a linear scan over loaded images, which is small
        /// (typically tens, not thousands) and runs at most 32 times per thread
        /// per tick. A PC outside every image is attributed to module 0 with its
        /// raw address as offset so the frame is not silently dropped.
        fn frame_for(&self, address: u64) -> Frame {
            let mut best: Option<(u64, u32)> = None;
            for (index, header) in self.headers.iter().enumerate() {
                if *header <= address {
                    let module = u32::try_from(index).unwrap_or(u32::MAX);
                    if best.is_none_or(|(base, _)| *header > base) {
                        best = Some((*header, module));
                    }
                }
            }
            match best {
                Some((header, module)) => Frame {
                    module,
                    offset: address - header,
                },
                None => Frame {
                    module: 0,
                    offset: address,
                },
            }
        }
    }

    /// Read `out.len() * 8` bytes from this task without crashing on a bad
    /// address.
    fn read_memory(address: u64, out: &mut [u64]) -> bool {
        if address == 0 {
            return false;
        }
        let size = std::mem::size_of_val(out);
        let mut read = 0usize;
        let result = unsafe {
            vm_read_overwrite(
                mach_task_self(),
                address as usize,
                size,
                out.as_mut_ptr() as usize,
                &mut read,
            )
        };
        result == KERN_SUCCESS && read == size
    }

    /// Whether `next_fp` could be the caller's frame pointer above `fp`.
    fn plausible_frame(fp: u64, next_fp: u64, sp: u64) -> bool {
        if fp < sp || fp >= sp.saturating_add(STACK_LIMIT) {
            return false;
        }
        if !fp.is_multiple_of(8) || !next_fp.is_multiple_of(8) {
            return false;
        }
        next_fp > fp && next_fp - fp <= STACK_LIMIT
    }

    /// Copy `out.len()` bytes out of this task, or report that the range is not
    /// mapped. The caller never dereferences the image pointer directly.
    fn read_bytes(address: usize, out: &mut [u8]) -> bool {
        if address == 0 {
            return false;
        }
        let mut read = 0usize;
        let result = unsafe {
            vm_read_overwrite(
                mach_task_self(),
                address,
                out.len(),
                out.as_mut_ptr() as usize,
                &mut read,
            )
        };
        result == KERN_SUCCESS && read == out.len()
    }

    /// Parse one image's `LC_UUID`.
    ///
    /// The header and its load commands are read with `vm_read_overwrite`, so a
    /// malformed or racing image yields `None` instead of an out-of-bounds
    /// dereference. `header` is dyld's address, not a pointer this module reads
    /// through.
    unsafe fn uuid_of(header: *const MachHeader64) -> Option<String> {
        let mut header_bytes = [0u8; 32];
        if !read_bytes(header as usize, &mut header_bytes) {
            return None;
        }
        let magic = u32::from_le_bytes(header_bytes[0..4].try_into().ok()?);
        if magic != 0xfeed_facf {
            return None;
        }
        let ncmds = u32::from_le_bytes(header_bytes[16..20].try_into().ok()?);
        let sizeofcmds = u32::from_le_bytes(header_bytes[20..24].try_into().ok()?);
        if ncmds > 4096 || sizeofcmds > 1024 * 1024 {
            return None;
        }
        let mut commands = vec![0u8; sizeofcmds as usize];
        let start = (header as usize).checked_add(std::mem::size_of::<MachHeader64>())?;
        if !read_bytes(start, &mut commands) {
            return None;
        }
        let mut cursor = 0usize;
        for _ in 0..ncmds {
            if cursor + std::mem::size_of::<LoadCommand>() > commands.len() {
                return None;
            }
            let cmd = u32::from_le_bytes(commands[cursor..cursor + 4].try_into().ok()?);
            let size =
                u32::from_le_bytes(commands[cursor + 4..cursor + 8].try_into().ok()?) as usize;
            if size < std::mem::size_of::<LoadCommand>() || cursor + size > commands.len() {
                return None;
            }
            if cmd == LC_UUID && size >= std::mem::size_of::<UuidCommand>() {
                let uuid: [u8; 16] = commands[cursor + 8..cursor + 24].try_into().ok()?;
                return Some(format_uuid(&uuid));
            }
            cursor += size;
        }
        None
    }

    fn format_uuid(bytes: &[u8; 16]) -> String {
        format!(
            "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
            bytes[0],
            bytes[1],
            bytes[2],
            bytes[3],
            bytes[4],
            bytes[5],
            bytes[6],
            bytes[7],
            bytes[8],
            bytes[9],
            bytes[10],
            bytes[11],
            bytes[12],
            bytes[13],
            bytes[14],
            bytes[15]
        )
    }

    #[cfg(test)]
    mod port_tests {
        use super::*;

        /// Set in the isolated child process this test starts for its own run.
        const ISOLATED_CHILD: &str = "HAPX_PERF_PORT_REF_TEST_CHILD";

        /// Every `task_threads` call inserts a send right per returned thread.
        /// Before this test existed the sampler released only the array and grew
        /// the port space by one reference per thread per tick.
        ///
        /// The measurement counts **this process's** Mach thread-port send
        /// rights, so any other test that probes or samples concurrently changes
        /// it (observed 59→73 under the full parallel suite). A `Mutex` cannot
        /// isolate it without reaching into production code, so the test body is
        /// re-run in a private test-harness process that selects only this test
        /// with `--exact`; the environment marker stops the recursive spawn.
        #[test]
        fn repeated_probes_and_ticks_do_not_grow_thread_port_references() {
            if std::env::var_os(ISOLATED_CHILD).is_none() {
                let executable = std::env::current_exe().expect("the test binary path");
                let status = std::process::Command::new(executable)
                    .args([
                        "--exact",
                        "perf::cpu::imp::port_tests::repeated_probes_and_ticks_do_not_grow_thread_port_references",
                        "--nocapture",
                    ])
                    .env(ISOLATED_CHILD, "1")
                    .status()
                    .expect("start the isolated port-reference test process");
                assert!(
                    status.success(),
                    "the isolated port-reference test failed: {status}"
                );
                return;
            }
            let before = thread_port_send_refs();
            for _ in 0..50 {
                super::super::available().expect("the macOS probe works");
            }
            let capability = super::super::available().expect("the macOS probe works");
            let mut sampler = Sampler::new(capability).expect("the sampler starts");
            for _ in 0..50 {
                let _ = sampler.tick(0, true);
            }
            let after = thread_port_send_refs();
            assert!(
                after <= before + 10,
                "thread-port send references grew from {before} to {after} across 50 probes and \
                 ticks; each task_threads result must deallocate every thread port"
            );
        }
    }
}
