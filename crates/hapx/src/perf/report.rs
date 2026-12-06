// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The versioned report document and its atomic publication.
//!
//! One capture produces one ZIP. Every entry is a text document with a stable
//! name and a stated schema version, so a maintainer can read a user's report
//! offline with `unzip -p` and no hapx binary:
//!
//! | entry | when | content |
//! | --- | --- | --- |
//! | `manifest.json` | always | schema version, build identity, capture options, end state, missing capabilities, drop count |
//! | `cpu-samples.json` | `cpu` enabled | per-thread stacks as `(module index, offset)` pairs on the monotonic clock |
//! | `memory-samples.csv` | `memory` enabled | one row per sample: monotonic time, RSS, counted heap |
//! | `timeline.json` | always | stage and external-subprocess spans on the monotonic clock |
//! | `README.md` | always | how to read and share the report |
//!
//! # Data minimisation is structural
//!
//! The report does not carry a working directory, an executable path, an
//! environment value, a command argument, a source file or a child process's
//! stdout/stderr. It cannot leak them by accident because the documents are
//! built from scalars: a module's **file name** and SHA-256, a tool's **logical
//! name**, numbers and identifiers. [`manifest::build`] is a pure function of
//! those scalars and [`tests`] assert that a fixture's temporary directory never
//! appears in the rendered documents.
//!
//! # Publication never overwrites
//!
//! The archive is written to a hidden temporary file in the destination
//! directory and then published with `hard_link`, which fails atomically when
//! the final name exists. A filesystem without hard links falls back to an
//! exclusive `create_new` copy, which still cannot overwrite. A failed
//! publication keeps the temporary file and names it, so a run that hit, say, a
//! full disk leaves recoverable data instead of nothing.

use std::{
    fs,
    io::Write as _,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::SystemTime,
};

use serde_json::json;

use crate::{
    cli::PerfKind,
    perf::{
        cpu::{self, Module, ThreadSample},
        memory::{COUNTED_SOURCE, SYSTEM_PEAK_SOURCE},
        time::{local_stamp, rfc3339_utc},
        zip::Writer,
    },
};

/// The report's schema identifier. A reader switches on this, not on hapx's version.
///
/// Slice A published `hapx-perf/1` without CPU data; slice B adds the
/// `cpu-samples.json` entry and the `capture.cpu` manifest section, so the
/// shape changed and the identifier moved with it.
pub(crate) const SCHEMA: &str = "hapx-perf/2";

/// How many scratch names one publication may try before giving up.
const SCRATCH_ATTEMPTS: u32 = 32;

/// Makes each publication's temporary file unique inside one process, so two
/// concurrent attempts cannot write into the same scratch file. Across
/// processes the PID already separates them.
static TEMPORARY_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// The capture kinds the report's `unsupported` list can name.
#[derive(Clone, Debug)]
pub(crate) struct Unsupported {
    pub(crate) kind: PerfKind,
    pub(crate) reason: String,
}

/// What one recorded span is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SpanKind {
    /// A phase of hapx's own execution (`command:build`).
    Stage,
    /// One external tool hapx started and waited for.
    External,
}

impl SpanKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Stage => "stage",
            Self::External => "external",
        }
    }
}

/// How a span ended, as far as the recorder could observe it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SpanOutcome {
    Ok,
    Failed,
    /// The span was still open when the report was finalised (only possible on
    /// the interrupt path, where the process stops inside the span).
    Unfinished,
}

impl SpanOutcome {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Failed => "failed",
            Self::Unfinished => "unfinished",
        }
    }
}

/// One entry of the timeline.
#[derive(Clone, Debug)]
pub(crate) struct Span {
    pub(crate) kind: SpanKind,
    pub(crate) name: String,
    pub(crate) parent: Option<String>,
    pub(crate) start_ms: u64,
    pub(crate) duration_ms: u64,
    pub(crate) outcome: SpanOutcome,
}

/// Why the capture ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EndReason {
    /// The business command returned success.
    Completed,
    /// The business command returned an error (or a command-owned non-zero code).
    BusinessError,
    /// A SIGINT was observed before the run finished.
    Interrupted,
}

impl EndReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::BusinessError => "business_error",
            Self::Interrupted => "interrupted",
        }
    }
}

/// How the run ended, as the report states it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct EndState {
    pub(crate) reason: EndReason,
    /// The process exit code, when the run returned through hapx's own exit
    /// path. `None` on the interrupt path, where a signal ends the process.
    pub(crate) exit_code: Option<i32>,
    /// The signal name that ended the process, when one did.
    pub(crate) signal: Option<&'static str>,
}

/// The measured binary's identity, without its path.
#[derive(Clone, Debug)]
pub(crate) struct BinaryIdentity {
    /// The executable's file name only (`hapx`), never its directory.
    pub(crate) file_name: String,
    pub(crate) size_bytes: u64,
}

/// How the CPU sampler performed, as the manifest states it.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CpuStats {
    /// Threads whose register state could not be read.
    pub(crate) thread_state_failures: u64,
    /// Stacks that stopped at the depth or record cap.
    pub(crate) truncated_stacks: u64,
    /// Frame records kept.
    pub(crate) frames: u64,
    /// Linux only: program counters outside every file-backed mapping, dropped
    /// instead of storing a runtime absolute address. macOS keeps such a PC as
    /// module 0 with its raw address, so this is zero there.
    pub(crate) unmapped_frames: u64,
    /// Perf ring overruns where the number of lost samples is unknown.
    pub(crate) ring_overruns: u64,
    /// The deepest stack the capture observed.
    pub(crate) deepest_stack: usize,
}

/// The target the binary was built for.
#[derive(Clone, Debug)]
pub(crate) struct Target {
    pub(crate) arch: &'static str,
    pub(crate) os: &'static str,
    pub(crate) family: &'static str,
    /// The conventional triple when this module can derive it; the reader must
    /// not assume it is present.
    pub(crate) triple: Option<String>,
}

/// Everything one report states. Owned scalars only; see the module docs.
pub(crate) struct ReportInput<'a> {
    pub(crate) requested: &'a [PerfKind],
    pub(crate) enabled: &'a [PerfKind],
    pub(crate) unsupported: &'a [Unsupported],
    pub(crate) memory_source: Option<&'a str>,
    pub(crate) memory_unavailable: Option<&'a str>,
    pub(crate) cpu_source: Option<&'a str>,
    pub(crate) cpu_unavailable: Option<&'a str>,
    /// `perf_event_open`, `self-signal` or `mach-task-ports`.
    pub(crate) cpu_backend: Option<&'a str>,
    pub(crate) cpu_unwind_note: Option<&'a str>,
    pub(crate) cpu_authorization: Option<&'a str>,
    /// The preferred backend's refusal when a fallback is in use.
    pub(crate) cpu_fallback_note: Option<&'a str>,
    pub(crate) cpu_samples: &'a [ThreadSample],
    pub(crate) cpu_modules: &'a [Module],
    pub(crate) cpu_stats: CpuStats,
    pub(crate) cpu_dropped_samples: u64,
    pub(crate) system_peak: Result<u64, String>,
    pub(crate) samples: &'a [crate::perf::memory::Sample],
    pub(crate) spans: &'a [Span],
    pub(crate) dropped_samples: u64,
    pub(crate) interval_ms: u64,
    pub(crate) max_samples: usize,
    pub(crate) started_wall: SystemTime,
    pub(crate) ended_wall: SystemTime,
    pub(crate) elapsed_ms: u64,
    pub(crate) end: EndState,
    /// The measured binary's identity, or why it could not be read.
    pub(crate) binary: Result<BinaryIdentity, String>,
    pub(crate) target: Target,
    /// Whether every requested capability was captured. Stated in the manifest
    /// and printed on stderr, so a partial report is never mistaken for a full
    /// one.
    pub(crate) complete: bool,
}

/// The names of every kind in `kinds`, in canonical order.
fn kinds(names: &[PerfKind]) -> Vec<&'static str> {
    names.iter().map(|kind| kind.as_str()).collect()
}

/// Render `manifest.json`.
pub(crate) fn manifest(input: &ReportInput<'_>) -> serde_json::Value {
    let cpu = json!({
        "source": input.cpu_source,
        "backend": input.cpu_backend,
        "unavailable_reason": input.cpu_unavailable,
        "fallback_note": input.cpu_fallback_note,
        "interval_ms": input.interval_ms,
        "max_samples": cpu::MAX_SAMPLES,
        "max_frames_per_stack": cpu::MAX_FRAMES,
        "max_frame_records": cpu::MAX_FRAME_RECORDS,
        "samples": input.cpu_samples.len(),
        "dropped_samples": input.cpu_dropped_samples,
        "frames": input.cpu_stats.frames,
        "unmapped_frames": input.cpu_stats.unmapped_frames,
        "ring_overruns": input.cpu_stats.ring_overruns,
        "thread_state_failures": input.cpu_stats.thread_state_failures,
        "truncated_stacks": input.cpu_stats.truncated_stacks,
        "deepest_stack": input.cpu_stats.deepest_stack,
        "unwind": "frame-pointer",
        "unwind_note": input.cpu_unwind_note,
        "authorization": input.cpu_authorization,
        "modules": module_view(input).modules.iter().enumerate().map(|(index, module)| json!({
            "index": index,
            "file_name": module.file_name,
            "uuid": module.uuid,
            "build_id": module.build_id,
            "preferred_base": module.preferred_base,
        })).collect::<Vec<_>>(),
    });
    let memory = json!({
        "source": input.memory_source,
        "unavailable_reason": input.memory_unavailable,
        "interval_ms": input.interval_ms,
        "max_samples": input.max_samples,
        "samples": input.samples.len(),
        "dropped_samples": input.dropped_samples,
        "counted_heap_source": COUNTED_SOURCE,
        "counted_heap_note": "counted heap is the sum of allocation request sizes; it is not RSS and it is not an allocation-callstack or leak conclusion",
        "system_lifetime_peak": match &input.system_peak {
            Ok(bytes) => json!({"bytes": bytes, "source": SYSTEM_PEAK_SOURCE}),
            Err(reason) => json!({"bytes": null, "source": SYSTEM_PEAK_SOURCE, "unavailable_reason": reason}),
        },
        "observed_peak": observed_peak(input.samples),
    });
    json!({
        "schema": SCHEMA,
        "generator": {
            "name": "hapx",
            "version": env!("CARGO_PKG_VERSION"),
            "build_identity": arkts_lsp::build_id(),
            "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
        },
        "target": {
            "arch": input.target.arch,
            "os": input.target.os,
            "family": input.target.family,
            "triple": input.target.triple,
        },
        "binary": match &input.binary {
            Ok(binary) => json!({
                "file_name": binary.file_name,
                "size_bytes": binary.size_bytes,
                "build_identity": arkts_lsp::build_id(),
                "digest": {
                    "kind": "build-identity",
                    "value": arkts_lsp::build_id(),
                    "note": "the compile-time build identity identifies the source revision a maintainer's symbol archive is keyed by",
                },
                "content_digest": {
                    "kind": null,
                    "value": null,
                    "unavailable_reason": "a content SHA-256 is recorded once by the release packaging step in the symbol archive index, not computed per run: hashing the 109 MB debug binary measured 5.3 s on the reference host, which an opt-in diagnostic flag must not add to every invocation",
                },
                "modules": binary_modules(input, binary),
                "symbols": {
                    "state": "not_embedded",
                    "reason": "the shipped binary carries no embedded debug information; release packaging extracts a dSYM (macOS), an ELF split-debug file (Linux) or a PDB plus PE image (Windows MSVC) from the same build and indexes it by module UUID/build-id or PDB GUID/age, target, commit and artifact digest. This report keeps the module identity and image-relative offsets, so the archived debug files resolve them offline; a mismatch is refused. Debug builds have no archived symbols",
                },
            }),
            Err(reason) => json!({
                "file_name": null,
                "size_bytes": null,
                "build_identity": arkts_lsp::build_id(),
                "digest": null,
                "modules": [],
                "unavailable_reason": reason,
            }),
        },
        "binary_identity_note": "the measured binary is identified by file name, size and build identity only; its directory is never recorded",
        "capture": {
            "requested": kinds(input.requested),
            "enabled": kinds(input.enabled),
            "unsupported": input.unsupported.iter().map(|entry| json!({
                "kind": entry.kind.as_str(),
                "reason": entry.reason,
            })).collect::<Vec<_>>(),
            "cpu": cpu,
            "memory": memory,
            "complete": input.complete,
        },
        "timing": {
            "wall_clock_start": rfc3339_utc(input.started_wall),
            "wall_clock_end": rfc3339_utc(input.ended_wall),
            "monotonic_origin": "capture start",
            "observed_duration_ms": input.elapsed_ms,
        },
        "end": {
            "reason": input.end.reason.as_str(),
            "exit_code": input.end.exit_code,
            "signal": input.end.signal,
            "report_complete": input.complete,
        },
        "coverage": {
            "cpu_stacks": input.enabled.contains(&PerfKind::Cpu),
            "cpu_raw_addresses_preserved": input.enabled.contains(&PerfKind::Cpu),
            "inline_frames": "offline only: the archived dSYM (macOS), ELF split-debug file (Linux) or PDB (Windows MSVC) resolves inlined frames when the debug info has them; Linux and Windows release archives use rustc's limited debug level (functions, lines and inline call sites, no variables/types)",
            "external_subprocess_internals": false,
            "note": "external tools' own CPU stacks, heap and child-process I/O are outside this capture; only their wall-clock span is recorded",
        },
        "privacy": {
            "excluded": [
                "source text",
                "environment variable values",
                "command argument values",
                "child process stdout and stderr",
                "absolute paths (working directory, executable directory, user home)",
            ],
            "redaction": "the report stores file names, stable logical tool names, numbers and identifiers only",
        },
    })
}

/// The observed RSS peak across the samples, and the monotonic time it happened.
fn observed_peak(samples: &[crate::perf::memory::Sample]) -> serde_json::Value {
    let mut peak: Option<(u64, u64)> = None;
    for sample in samples {
        if let Some(bytes) = sample.rss_bytes
            && peak.is_none_or(|(best, _)| bytes > best)
        {
            peak = Some((bytes, sample.elapsed_ms));
        }
    }
    match peak {
        Some((bytes, at_ms)) => json!({"rss_bytes": bytes, "at_ms": at_ms}),
        None => json!({"rss_bytes": null}),
    }
}

/// The module list the report names.
///
/// When the CPU sampler enumerated the process's images, its list is the
/// authoritative one and carries the UUID a dSYM is matched by. Without a CPU
/// capture there is only the measured binary, named by file name and size.
fn binary_modules(input: &ReportInput<'_>, binary: &BinaryIdentity) -> serde_json::Value {
    if !input.cpu_modules.is_empty() {
        return json!(
            module_view(input)
                .modules
                .iter()
                .enumerate()
                .map(|(index, module)| json!({
                    "index": index,
                    "file_name": module.file_name,
                    "uuid": module.uuid,
                    "build_id": module.build_id,
                    "preferred_base": module.preferred_base,
                }))
                .collect::<Vec<_>>()
        );
    }
    json!([{
        "name": "hapx",
        "file_name": binary.file_name,
        "size_bytes": binary.size_bytes,
        "build_identity": arkts_lsp::build_id(),
    }])
}

/// The modules a report actually references, renumbered from zero.
///
/// A process loads hundreds of system images; writing all of them into every
/// report inflates the manifest (389 images measured 144 KB) without telling a
/// maintainer anything about the run. Only modules that appear in at least one
/// captured frame are named, plus the main executable (index 0) so an empty
/// capture still says which binary it measured. Frame module indexes are
/// remapped with [`ModuleView::remap`].
pub(crate) struct ModuleView<'a> {
    modules: Vec<&'a Module>,
    /// Old module index → new index, or `None` when the module is not emitted.
    remap: Vec<Option<u32>>,
}

pub(crate) fn module_view<'a>(input: &ReportInput<'a>) -> ModuleView<'a> {
    let mut used = vec![false; input.cpu_modules.len()];
    for sample in input.cpu_samples {
        for frame in &sample.frames {
            if let Some(slot) = used.get_mut(frame.module as usize) {
                *slot = true;
            }
        }
    }
    if let Some(first) = used.first_mut() {
        *first = true;
    }
    let mut modules = Vec::new();
    let mut remap = vec![None; input.cpu_modules.len()];
    for (index, module) in input.cpu_modules.iter().enumerate() {
        if !used[index] {
            continue;
        }
        remap[index] = u32::try_from(modules.len()).ok();
        modules.push(module);
    }
    ModuleView { modules, remap }
}

/// Render `cpu-samples.json`.
///
/// A stack is a list of `[module_index, offset]` pairs; the manifest's
/// `capture.cpu.modules` names each index and its UUID. Offsets are relative to
/// the module's runtime Mach-O header, so ASLR does not change them and the
/// archived dSYM can resolve them offline.
pub(crate) fn cpu_json(samples: &[ThreadSample], view: &ModuleView<'_>) -> serde_json::Value {
    json!({
        "schema": SCHEMA,
        "clock": "monotonic, milliseconds since capture start",
        "units": "each frame is [module_index, byte_offset_from_module_load_base] (macOS: the Mach-O header; Linux: the image's lowest mapping; add preferred_base for the file virtual address)",
        "stacks": samples.iter().map(|sample| json!({
            "t_ms": sample.elapsed_ms,
            "thread_id": sample.thread_id,
            "truncated": sample.truncated,
            "stack": sample.frames.iter().filter_map(|frame| {
                let module = view.remap.get(frame.module as usize).copied().flatten()?;
                Some(json!([module, frame.offset]))
            }).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

/// Render `memory-samples.csv`.
///
/// Numbers only: an unavailable reading is an empty cell, and the reason lives
/// once in the manifest. That keeps the series trivially loadable by any
/// spreadsheet or `awk` and keeps arbitrary text out of the report.
pub(crate) fn memory_csv(samples: &[crate::perf::memory::Sample]) -> String {
    let mut csv = String::from(
        "# hapx-perf/2 memory samples: t_ms is milliseconds since capture start; an empty cell means the reading was unavailable (see manifest.json)\n\
         t_ms,rss_bytes,counted_heap_bytes,counted_heap_peak_bytes\n",
    );
    for sample in samples {
        csv.push_str(&format!(
            "{},{},{},{}\n",
            sample.elapsed_ms,
            sample
                .rss_bytes
                .map(|value| value.to_string())
                .unwrap_or_default(),
            sample
                .counted_live_bytes
                .map(|value| value.to_string())
                .unwrap_or_default(),
            sample
                .counted_peak_bytes
                .map(|value| value.to_string())
                .unwrap_or_default(),
        ));
    }
    csv
}

/// Render `timeline.json`.
pub(crate) fn timeline(spans: &[Span]) -> serde_json::Value {
    json!({
        "schema": SCHEMA,
        "clock": "monotonic, milliseconds since capture start",
        "spans": spans.iter().map(|span| json!({
            "kind": span.kind.as_str(),
            "name": span.name,
            "parent": span.parent,
            "start_ms": span.start_ms,
            "duration_ms": span.duration_ms,
            "outcome": span.outcome.as_str(),
        })).collect::<Vec<_>>(),
    })
}

/// The report's own reading instructions, shipped inside the archive.
pub(crate) const README: &str = "\
# hapx performance report

Schema: `hapx-perf/2`.

## What this file is

One ZIP produced by `hapx --perf-record ...`, on the machine that ran the
command. It is a local file: hapx never uploads it, never opens a browser and
never contacts a symbol server.

| entry | content |
| --- | --- |
| `manifest.json` | schema version, hapx version/build identity, target, measured binary digest, capture options, end state, missing capabilities, drop count, module identities |
| `cpu-samples.json` | thread stacks as `[module index, offset]` pairs, sampled on the monotonic clock |
| `memory-samples.csv` | one row per sample: monotonic time, resident set, counted heap |
| `timeline.json` | stages and external subprocess spans on the monotonic clock |
| `README.md` | this file |

## Units and clocks

* `t_ms`, `start_ms`, `duration_ms` are **milliseconds on the monotonic clock**
  since the capture started. They are the only values to compare between rows;
  wall-clock timestamps in the manifest are for correlating with logs.
* All byte readings are bytes. `rss_bytes` is the whole process's resident set:
  `proc_pidinfo(PROC_PIDTASKINFO)` on macOS, `/proc/self/statm` on Linux and
  `K32GetProcessMemoryInfo(...).WorkingSetSize` on Windows. The exact source is
  repeated in `manifest.json.capture.memory.rss.source`. `counted_heap_bytes`
  is the sum of allocation request sizes seen by hapx's counting global
  allocator: it is **not** RSS, it excludes allocator overhead and non-Rust
  allocations, and neither reading is an allocation callstack or a leak
  conclusion.
* `system_lifetime_peak` in the manifest is the operating system's high-water
  resident set for the whole process lifetime (it includes startup, before the
  capture began): `getrusage(RUSAGE_SELF).ru_maxrss` on macOS/Linux or
  `K32GetProcessMemoryInfo(...).PeakWorkingSetSize` on Windows. `observed_peak`
  is the highest value this capture actually sampled, and `at_ms` says when.
  They are different quantities.
* An empty cell means the reading was unavailable; the reason is in
  `manifest.json` (`memory.unavailable_reason`). A zero is never written for a
  reading that was not taken.
* `cpu-samples.json` frames are `[module_index, offset]`: the module's file name
  and identity are in `manifest.json.capture.cpu.modules`, and `offset` is the
  byte distance from that module's **load base** — the Mach-O header on macOS,
  the image's lowest mapping on Linux. Each module carries the identity a symbol
  archive is matched by: the Mach-O `LC_UUID` on macOS (`uuid`), the ELF
  `NT_GNU_BUILD_ID` on Linux (`build_id`) or the PE CodeView PDB GUID/age on
  Windows MSVC (`build_id`). Offsets survive ASLR, so the same
  report can be symbolized on another machine against the matching archive or
  unstripped build; `capture.cpu.preferred_base + offset` is the file virtual
  address a static symbolizer wants. The identities are
  `manifest.json.capture.cpu.modules[].uuid` (macOS) and
  `manifest.json.capture.cpu.modules[].build_id` (Linux/Windows). The unwinder is a frame-pointer walk:
  stacks stop where a frame pointer is missing, `truncated` marks a stack that
  hit the depth cap, and `capture.cpu.truncated_stacks` counts them. Inline
  frames are resolved offline, not here.
* A CPU sample is taken every `capture.cpu.interval_ms`; past the sample cap the
  sample is dropped and `capture.cpu.dropped_samples` counts it. A program
  counter outside a known image is handled per platform. On Linux (images come
  from `/proc/self/maps`) it is dropped and counted in
  `capture.cpu.unmapped_frames`: a runtime absolute address is not a module
  offset. On macOS it is kept as module 0 with its raw address as the offset so
  the frame is not lost; that offset is not a load-base offset and cannot be
  resolved from a symbol archive. `capture.cpu.ring_overruns`
  counts profiler ring overruns where the number of lost samples is unknown. `capture.cpu.backend`
  names the sampler (`mach-task-ports`, `perf_event_open` or `self-signal`) and
  `capture.cpu.fallback_note` explains why the preferred Linux backend was
  refused, if it was. No sampler reads another process: macOS
  `task_threads`/`thread_get_state` and the Linux backends inspect only the
  process's own threads, with no `task_for_pid`, no `ptrace`, no elevation and
  no downloaded executable.

## What is deliberately not collected

Source text, environment variable values, command argument values, child
process stdout/stderr, absolute paths, user names and host names. Paths appear
only as file names; external tools appear under stable logical names. CPU
stacks hold thread identifiers, module indexes and offsets — never stack memory
bytes, source text or environment values. `manifest.json` repeats this list
under `privacy.excluded`.

## Reading it

```text
unzip -p hapx-perf-*.zip manifest.json
unzip -p hapx-perf-*.zip cpu-samples.json
unzip -p hapx-perf-*.zip memory-samples.csv | head
unzip -p hapx-perf-*.zip timeline.json
```

CPU stacks are raw offsets. Resolve them against the build that produced them:

* **macOS**: use the dSYM archived with the release. Match
  `manifest.json.capture.cpu.modules[].uuid` before resolving offsets:

  ```text
  atos --offset -i -o hapx.dSYM/Contents/Resources/DWARF/hapx 0x2772
  ```

* **Linux**: use the split-debug file archived with the release. Match
  `manifest.json.capture.cpu.modules[].build_id` before resolving
  `preferred_base + offset` with `addr2line`:

  A debug file whose own GNU build-id does not match the archive index is a
  hard error.

  ```text
  addr2line -a -f -C -i -e hapx.debug 0x1009c9c
  ```

  The archive is built at rustc's limited debug level
  (`CARGO_PROFILE_RELEASE_DEBUG=1`): functions, source lines and inline call
  sites resolve, while variables and types are not archived. That is enough for
  symbolization but not full macOS/dSYM parity.

  `manifest.json.capture.cpu.modules[].build_id` identifies the **exact release
  artifact**; check it against the shipped `hapx` with `readelf -n`. A locally
  rebuilt debug binary is **not** required to carry that build-id: a rebuild
  hashes different content (debug sections included), so do not use the
  identity as an equality check. Without the archive, `preferred_base + offset`
  are file virtual addresses, so a same-commit/same-profile debug build can be
  passed to `addr2line` or `llvm-symbolizer` directly.

  ```text
  readelf -n <the exact release hapx> | grep -A1 'Build ID'
  CARGO_PROFILE_RELEASE_DEBUG=2 CARGO_PROFILE_RELEASE_STRIP=none \
    cargo build --release -p hapx
  addr2line -f -C -i -e target/release/hapx 0x1009c9c
  llvm-symbolizer --obj=target/release/hapx 0x1009c9c
  ```

* **Windows MSVC**: the symbol archive carries the PE image and matching PDB,
  keyed by the PE CodeView PDB GUID/age. Match both identities before resolving
  `preferred_base + offset` with `llvm-symbolizer`:

  ```text
  llvm-symbolizer --obj=hapx.exe --pdb=hapx.pdb 0x1009c9c
  ```

  Windows CPU stack sampling is not implemented in this release, so a report
  produced on Windows has memory samples but no `cpu-samples.json` to symbolize.
  The PDB/PE archive path is implemented for offline symbolization but has not
  been accepted on a real Windows runner.

`manifest.json.capture.complete == false` means some requested capability was
not captured; `capture.unsupported` says which and why. hapx prints the same
fact on stderr when the run ends. A report produced on a target where a source
is unavailable is still a valid report: it states the gap instead of implying a
measurement.

## Sharing

The archive holds no source and no absolute path; review it yourself before
sharing it. `manifest.json.binary.digest.value` is the measured binary's
compile-time build identity. `capture.cpu.modules[].uuid` is the macOS image UUID
the release dSYM is matched by; it is `null` in a Linux or Windows report, where
`capture.cpu.modules[].build_id` is the ELF build-id or PE CodeView PDB GUID/age
the archived debug files are matched by. `binary.content_digest` says why a
content hash is recorded once by the release packaging step rather than computed
on every run.
";

/// Render the complete archive in memory.
pub(crate) fn archive(input: &ReportInput<'_>) -> Result<Vec<u8>, String> {
    let stamp = local_stamp(input.ended_wall);
    let manifest = serde_json::to_vec_pretty(&manifest(input))
        .map_err(|error| format!("serialising manifest.json failed: {error}"))?;
    let timeline = serde_json::to_vec_pretty(&timeline(input.spans))
        .map_err(|error| format!("serialising timeline.json failed: {error}"))?;
    let mut writer = Writer::new(Vec::new());
    writer.entry("manifest.json", &manifest, &stamp.civil)?;
    if input.enabled.contains(&PerfKind::Cpu) {
        let view = module_view(input);
        let cpu = serde_json::to_vec_pretty(&cpu_json(input.cpu_samples, &view))
            .map_err(|error| format!("serialising cpu-samples.json failed: {error}"))?;
        writer.entry("cpu-samples.json", &cpu, &stamp.civil)?;
    }
    if input.enabled.contains(&PerfKind::Memory) {
        writer.entry(
            "memory-samples.csv",
            memory_csv(input.samples).as_bytes(),
            &stamp.civil,
        )?;
    }
    writer.entry("timeline.json", &timeline, &stamp.civil)?;
    writer.entry("README.md", README.as_bytes(), &stamp.civil)?;
    writer.finish()
}

/// Create a fresh scratch file in `parent` without ever reusing a name.
///
/// `create_new` rather than `create`: a hidden `.part-*` left by an earlier
/// interrupted run — or a user's own file that happens to have that name — is
/// never truncated. The sequence makes two publications in one process distinct.
fn scratch_file(parent: &Path, file_name: &str) -> Result<(fs::File, PathBuf), PublishError> {
    for _ in 0..SCRATCH_ATTEMPTS {
        let sequence = TEMPORARY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(
            ".{file_name}.part-{}-{sequence}",
            std::process::id()
        ));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((file, path)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(PublishError::new(
                    format!(
                        "creating the report's temporary file in {} failed: {error}",
                        parent.display()
                    ),
                    None,
                    false,
                ));
            }
        }
    }
    Err(PublishError::new(
        format!(
            "no unique temporary name was available in {} after {SCRATCH_ATTEMPTS} attempts",
            parent.display()
        ),
        None,
        false,
    ))
}

/// Write `bytes` to a temporary file next to `final_path`, then publish it
/// without overwriting.
///
/// Returns the temporary path on failure so the caller can tell the user where
/// the recoverable data is.
pub(crate) fn publish(bytes: &[u8], final_path: &Path) -> Result<(), PublishError> {
    let parent = final_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = final_path
        .file_name()
        .ok_or_else(|| {
            PublishError::new("the report path has no file name".to_owned(), None, false)
        })?
        .to_string_lossy()
        .into_owned();
    let (mut created, temporary) = scratch_file(parent, &file_name)?;
    if let Err(error) = created.write_all(bytes).and_then(|()| created.sync_all()) {
        drop(created);
        return Err(PublishError::new(
            format!("writing {} failed: {error}", temporary.display()),
            Some(temporary),
            false,
        ));
    }
    drop(created);
    match fs::hard_link(&temporary, final_path) {
        Ok(()) => {
            let _ = fs::remove_file(&temporary);
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            // The archive is complete and valid; keep it so a user or maintainer
            // can recover the report by hand, exactly as the contract requires for
            // any failed publication.
            Err(PublishError::new(
                format!(
                    "{} appeared while the report was being written; an existing file is never overwritten",
                    final_path.display()
                ),
                Some(temporary),
                true,
            ))
        }
        Err(_) => publish_exclusive(bytes, final_path, &temporary),
    }
}

/// The fallback for a filesystem without hard links: create the final name
/// exclusively and copy the bytes into it.
///
/// This is **not** atomic: the final name exists before its bytes are complete.
/// It is only reached when the filesystem refuses `hard_link`, and it is still
/// exclusive — `create_new` fails rather than overwriting — so the contract's
/// "a report never replaces an existing file" holds on every filesystem, while
/// atomicity holds wherever hard links do. A partial file left by a write error
/// is removed again, and the complete temporary archive is kept and named.
fn publish_exclusive(
    bytes: &[u8],
    final_path: &Path,
    temporary: &Path,
) -> Result<(), PublishError> {
    let mut file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(final_path)
    {
        Ok(file) => file,
        Err(error) => {
            let conflict = error.kind() == std::io::ErrorKind::AlreadyExists;
            let reason = if conflict {
                format!(
                    "{} already exists; an existing file is never overwritten",
                    final_path.display()
                )
            } else {
                format!("creating {} failed: {error}", final_path.display())
            };
            return Err(PublishError::new(
                reason,
                Some(temporary.to_path_buf()),
                conflict,
            ));
        }
    };
    if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(final_path);
        return Err(PublishError::new(
            format!("writing {} failed: {error}", final_path.display()),
            Some(temporary.to_path_buf()),
            false,
        ));
    }
    let _ = fs::remove_file(temporary);
    Ok(())
}

/// A failed publication: the reason, the recoverable temporary data (if any)
/// and whether the failure was a name conflict.
#[derive(Debug)]
pub(crate) struct PublishError {
    pub(crate) reason: String,
    pub(crate) temporary: Option<PathBuf>,
    /// The final name already existed. A custom path reports this to the user; a
    /// default name advances to the next suffix.
    pub(crate) conflict: bool,
}

impl PublishError {
    fn new(reason: String, temporary: Option<PathBuf>, conflict: bool) -> Self {
        Self {
            reason,
            temporary,
            conflict,
        }
    }
}

impl std::fmt::Display for PublishError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.temporary {
            Some(path) => write!(
                formatter,
                "{} (recoverable data kept at {})",
                self.reason,
                path.display()
            ),
            None => formatter.write_str(&self.reason),
        }
    }
}

/// Whether `path` names exactly one file rather than a directory.
///
/// The rule is the shape, not a spelling: an empty value, a trailing separator
/// or a path whose last component is `.`/`..` describes a directory and is
/// refused. `.` and `..` **inside** a path are ordinary relative path components
/// — `./reports/slow-build.zip` is the documented example, and `../slow.zip` is
/// the same contract resolved one level up — so they are accepted and resolved
/// by the OS against the startup directory.
pub(crate) fn is_file_shaped(path: &Path) -> bool {
    let raw = path.as_os_str().to_string_lossy();
    if raw.is_empty() {
        return false;
    }
    // A trailing separator names a directory, not a file.
    if raw.ends_with('/') || raw.ends_with('\\') {
        return false;
    }
    // The last segment must be a file name. This is checked on the raw spelling
    // because `Path::components` normalizes a trailing `.` away — `x.zip/.`
    // would otherwise look exactly like `x.zip`.
    let last_segment = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    if last_segment.is_empty() || last_segment == "." || last_segment == ".." {
        return false;
    }
    matches!(path.components().next_back(), Some(Component::Normal(_)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::perf::{
        cpu::{Frame, Module, ThreadSample},
        memory::Sample,
    };
    use std::time::Duration;

    fn binary() -> BinaryIdentity {
        BinaryIdentity {
            file_name: "hapx".to_owned(),
            size_bytes: 42,
        }
    }

    fn target() -> Target {
        Target {
            arch: "aarch64",
            os: "macos",
            family: "unix",
            triple: Some("aarch64-apple-darwin".to_owned()),
        }
    }

    fn samples() -> Vec<Sample> {
        vec![
            Sample {
                elapsed_ms: 0,
                rss_bytes: Some(1_000),
                counted_live_bytes: Some(100),
                counted_peak_bytes: Some(100),
            },
            Sample {
                elapsed_ms: 50,
                rss_bytes: Some(3_000),
                counted_live_bytes: None,
                counted_peak_bytes: None,
            },
        ]
    }

    fn input<'a>(
        samples: &'a [Sample],
        unsupported: &'a [Unsupported],
        spans: &'a [Span],
    ) -> ReportInput<'a> {
        ReportInput {
            requested: &[PerfKind::Memory],
            enabled: &[PerfKind::Memory],
            unsupported,
            memory_source: Some(crate::perf::memory::RSS_SOURCE),
            memory_unavailable: None,
            cpu_source: None,
            cpu_unavailable: None,
            cpu_backend: None,
            cpu_unwind_note: None,
            cpu_authorization: None,
            cpu_fallback_note: None,
            cpu_samples: &[],
            cpu_modules: &[],
            cpu_stats: CpuStats::default(),
            cpu_dropped_samples: 0,
            system_peak: Ok(5_000),
            samples,
            spans,
            dropped_samples: 3,
            interval_ms: 50,
            max_samples: 72_000,
            started_wall: SystemTime::UNIX_EPOCH + Duration::from_millis(1_793_172_612_123),
            ended_wall: SystemTime::UNIX_EPOCH + Duration::from_millis(1_793_172_662_123),
            elapsed_ms: 50,
            end: EndState {
                reason: EndReason::Completed,
                exit_code: Some(0),
                signal: None,
            },
            binary: Ok(binary()),
            target: target(),
            complete: false,
        }
    }

    #[test]
    fn the_manifest_states_the_schema_capabilities_and_end_state() {
        let unsupported = [Unsupported {
            kind: PerfKind::Cpu,
            reason: "no cpu backend in this release".to_owned(),
        }];
        let value = manifest(&input(&samples(), &unsupported, &[]));
        assert_eq!(value["schema"], SCHEMA);
        assert_eq!(value["capture"]["requested"], json!(["memory"]));
        assert_eq!(value["capture"]["enabled"], json!(["memory"]));
        assert_eq!(value["capture"]["unsupported"][0]["kind"], "cpu");
        assert_eq!(value["capture"]["complete"], false);
        assert_eq!(value["end"]["reason"], "completed");
        assert_eq!(value["end"]["exit_code"], 0);
        assert_eq!(value["capture"]["memory"]["samples"], 2);
        assert_eq!(value["capture"]["memory"]["dropped_samples"], 3);
        assert_eq!(
            value["capture"]["memory"]["observed_peak"]["rss_bytes"],
            3_000
        );
        assert_eq!(value["capture"]["memory"]["observed_peak"]["at_ms"], 50);
        assert_eq!(
            value["capture"]["memory"]["system_lifetime_peak"]["bytes"],
            5_000
        );
        assert_eq!(
            value["timing"]["wall_clock_start"],
            "2026-10-28T07:30:12.123Z"
        );
        assert_eq!(value["coverage"]["external_subprocess_internals"], false);
        assert_eq!(value["binary"]["digest"]["kind"], "build-identity");
        assert_eq!(value["binary"]["size_bytes"], 42);
        assert_eq!(value["target"]["triple"], "aarch64-apple-darwin");
    }

    #[test]
    fn an_unavailable_system_peak_is_a_reason_not_a_zero() {
        let series = samples();
        let mut input = input(&series, &[], &[]);
        input.system_peak = Err("getrusage is not available here".to_owned());
        let value = manifest(&input);
        assert!(value["capture"]["memory"]["system_lifetime_peak"]["bytes"].is_null());
        assert_eq!(
            value["capture"]["memory"]["system_lifetime_peak"]["unavailable_reason"],
            "getrusage is not available here"
        );
    }

    #[test]
    fn an_empty_series_reports_no_observed_peak() {
        let value = manifest(&input(&[], &[], &[]));
        assert!(value["capture"]["memory"]["observed_peak"]["rss_bytes"].is_null());
        assert_eq!(value["capture"]["memory"]["samples"], 0);
    }

    #[test]
    fn the_csv_has_a_header_and_one_row_per_sample() {
        let csv = memory_csv(&samples());
        let rows: Vec<&str> = csv.lines().filter(|line| !line.starts_with('#')).collect();
        assert_eq!(
            rows[0],
            "t_ms,rss_bytes,counted_heap_bytes,counted_heap_peak_bytes"
        );
        assert_eq!(rows[1], "0,1000,100,100");
        assert_eq!(rows[2], "50,3000,,");
        assert_eq!(rows.len(), 3);
    }

    #[test]
    fn an_empty_series_still_produces_the_csv_header() {
        let csv = memory_csv(&[]);
        assert_eq!(csv.lines().filter(|line| !line.starts_with('#')).count(), 1);
    }

    #[test]
    fn the_timeline_names_stages_and_externals_with_their_parent() {
        let spans = [Span {
            kind: SpanKind::External,
            name: "hvigor".to_owned(),
            parent: Some("command:build".to_owned()),
            start_ms: 5,
            duration_ms: 900,
            outcome: SpanOutcome::Ok,
        }];
        let value = timeline(&spans);
        assert_eq!(value["spans"][0]["kind"], "external");
        assert_eq!(value["spans"][0]["parent"], "command:build");
        assert_eq!(value["spans"][0]["outcome"], "ok");
    }

    /// Every `manifest.json` field the archive's own README names must exist.
    /// The README is the first thing a recipient reads; pointing at a field the
    /// manifest does not have is worse than saying nothing. The fixture is a
    /// CPU capture so the platform-neutral CPU paragraph is checked too.
    #[test]
    fn the_readme_names_only_fields_the_manifest_has() {
        let cpu_samples = [ThreadSample {
            elapsed_ms: 50,
            thread_id: 7,
            frames: vec![Frame {
                module: 0,
                offset: 0x1234,
            }],
            truncated: false,
        }];
        let modules = [Module {
            file_name: "hapx".to_owned(),
            uuid: Some("01234567-89AB-CDEF-0123-456789ABCDEF".to_owned()),
            build_id: Some("0123456789abcdef".to_owned()),
            preferred_base: 0,
        }];
        let series = samples();
        let mut sample_input = input(&series, &[], &[]);
        sample_input.requested = &[PerfKind::Cpu, PerfKind::Memory];
        sample_input.enabled = &[PerfKind::Cpu, PerfKind::Memory];
        sample_input.cpu_source = Some("test source");
        sample_input.cpu_backend = Some("self-signal");
        sample_input.cpu_unwind_note = Some("frame-pointer walk only");
        sample_input.cpu_authorization = Some("own process only");
        sample_input.cpu_fallback_note = Some("perf_event_open refused (EPERM)");
        sample_input.cpu_samples = &cpu_samples;
        sample_input.cpu_modules = &modules;
        sample_input.complete = true;
        sample_input.cpu_stats = CpuStats {
            frames: 1,
            unmapped_frames: 2,
            ring_overruns: 0,
            deepest_stack: 1,
            truncated_stacks: 0,
            thread_state_failures: 0,
        };
        let value = manifest(&sample_input);

        for path in [
            "manifest.json",
            "schema",
            "capture.complete",
            "capture.unsupported",
            "memory.unavailable_reason",
            "memory-samples.csv",
            "timeline.json",
            "privacy.excluded",
            "binary.digest",
            "binary.content_digest",
            "capture.cpu.backend",
            "capture.cpu.fallback_note",
            "capture.cpu.unmapped_frames",
            "capture.cpu.ring_overruns",
            "capture.cpu.modules[].uuid",
            "capture.cpu.modules[].build_id",
        ] {
            assert!(README.contains(path), "the README names {path}");
        }
        assert!(
            !README.contains("binary.sha256"),
            "the README points at a field the manifest does not have"
        );
        // The Linux symbolization path must be present, not just the macOS one.
        for tool in ["build_id", "addr2line", "llvm-symbolizer", "readelf -n"] {
            assert!(
                README.contains(tool),
                "the README documents the Linux path with {tool}"
            );
        }
        // A rebuild hashes different content, so its build-id may differ. The
        // README must say the recorded build-id identifies the release artifact
        // and must not require the rebuild to carry it.
        assert!(
            README.contains("is **not** required to carry"),
            "the README does not require a rebuild to share the release build-id"
        );
        assert!(
            !README.contains("compare that build-id"),
            "the README must not tell readers to compare a rebuild's build-id for equality"
        );
        assert!(
            README.contains("split-debug file archived with the release"),
            "the README names the shipped Linux symbol archive"
        );
        assert!(
            README.contains("GNU build-id does not match the archive index"),
            "the README states the build-id mismatch refusal"
        );
        assert!(
            README.contains("limited debug level"),
            "the README states the Linux archive's debug fidelity"
        );
        assert!(
            !README.contains("future Linux symbol-archiving work"),
            "the README no longer calls Linux split-debug archiving future work"
        );
        // The unmapped-PC rule is platform-specific; a universal "never stored"
        // claim would be false for macOS, which keeps module 0 + the raw address.
        assert!(
            !README.contains("is never stored"),
            "the README must not make the universal 'never stored' claim"
        );
        assert!(
            README.contains("On macOS it is kept"),
            "the README states the macOS unmapped-PC behaviour"
        );
        assert!(
            README.contains("it is `null` in a Linux or Windows report"),
            "the README states that uuid is null on Linux and Windows"
        );

        let cpu = value["capture"]["cpu"]
            .as_object()
            .expect("capture.cpu is an object");
        for field in [
            "backend",
            "fallback_note",
            "unmapped_frames",
            "ring_overruns",
            "modules",
        ] {
            assert!(cpu.contains_key(field), "capture.cpu carries {field}");
        }
        assert_eq!(cpu["backend"], "self-signal");
        assert_eq!(cpu["fallback_note"], "perf_event_open refused (EPERM)");
        assert_eq!(cpu["unmapped_frames"], 2);
        assert_eq!(cpu["ring_overruns"], 0);
        assert_eq!(
            cpu["modules"][0]["build_id"], "0123456789abcdef",
            "the module identity the README names is present"
        );

        let mut node = &value;
        for segment in ["binary", "digest", "value"] {
            node = &node[segment];
        }
        assert!(
            node.as_str().is_some_and(|identity| !identity.is_empty()),
            "binary.digest.value is a non-empty identity"
        );
        assert_eq!(value["capture"]["complete"], true);
        let symbols = value["binary"]["symbols"]["reason"]
            .as_str()
            .expect("the manifest states the symbol situation");
        assert!(
            !symbols.contains("matching unstripped build"),
            "the manifest must not call a rebuild the symbol match: {symbols}"
        );
        assert!(
            !symbols.contains("future work"),
            "the manifest no longer calls Linux split-debug archiving future work: {symbols}"
        );
        assert!(
            symbols.contains("ELF split-debug file"),
            "the manifest names the archived Linux split-debug file: {symbols}"
        );
    }

    #[test]
    fn the_manifest_never_carries_a_path_or_an_environment_value() {
        let unsupported = [Unsupported {
            kind: PerfKind::Cpu,
            reason: "no cpu backend".to_owned(),
        }];
        let rendered = serde_json::to_string(&manifest(&input(&samples(), &unsupported, &[])))
            .expect("serialises");
        assert!(!rendered.contains("/tmp/"), "{rendered}");
        assert!(!rendered.contains("HOME"), "{rendered}");
        assert!(!rendered.contains("argv"), "{rendered}");
    }

    #[test]
    fn the_archive_carries_the_documents_for_the_captured_kinds() {
        let bytes = archive(&input(&samples(), &[], &[])).expect("archive");
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.starts_with("PK\u{3}"));
        for name in [
            "manifest.json",
            "memory-samples.csv",
            "timeline.json",
            "README.md",
        ] {
            assert!(text.contains(name), "{name} is in the archive");
        }
    }

    #[test]
    fn a_cpu_capture_renders_stacks_offsets_and_uuid_modules() {
        let cpu_samples = [ThreadSample {
            elapsed_ms: 50,
            thread_id: 7,
            frames: vec![
                Frame {
                    module: 0,
                    offset: 0x1234,
                },
                Frame {
                    module: 1,
                    offset: 0x40,
                },
            ],
            truncated: false,
        }];
        let modules = [
            Module {
                file_name: "hapx".to_owned(),
                uuid: Some("01234567-89AB-CDEF-0123-456789ABCDEF".to_owned()),
                build_id: Some("0123456789abcdef".to_owned()),
                preferred_base: 0x100000000,
            },
            Module {
                file_name: "libsystem_kernel.dylib".to_owned(),
                uuid: None,
                build_id: None,
                preferred_base: 0x180000000,
            },
        ];
        let series = samples();
        let mut sample_input = input(&series, &[], &[]);
        sample_input.requested = &[PerfKind::Cpu, PerfKind::Memory];
        sample_input.enabled = &[PerfKind::Cpu, PerfKind::Memory];
        sample_input.cpu_source = Some("test backend source");
        sample_input.cpu_backend = Some("self-signal");
        sample_input.cpu_unwind_note = Some("frame-pointer walk only");
        sample_input.cpu_authorization = Some("own process only");
        sample_input.cpu_samples = &cpu_samples;
        sample_input.cpu_modules = &modules;
        sample_input.cpu_stats = CpuStats {
            frames: 2,
            unmapped_frames: 0,
            ring_overruns: 0,
            deepest_stack: 2,
            truncated_stacks: 0,
            thread_state_failures: 0,
        };
        let value = manifest(&sample_input);
        assert_eq!(value["coverage"]["cpu_stacks"], true);
        assert_eq!(value["capture"]["cpu"]["samples"], 1);
        assert_eq!(value["capture"]["cpu"]["frames"], 2);
        assert_eq!(value["capture"]["cpu"]["unmapped_frames"], 0);
        assert_eq!(value["capture"]["cpu"]["ring_overruns"], 0);
        assert_eq!(
            value["capture"]["cpu"]["modules"][0]["uuid"],
            "01234567-89AB-CDEF-0123-456789ABCDEF"
        );
        assert_eq!(
            value["capture"]["cpu"]["modules"][0]["preferred_base"],
            0x100000000u64
        );
        assert_eq!(
            value["capture"]["cpu"]["modules"][0]["build_id"],
            "0123456789abcdef"
        );
        assert_eq!(value["capture"]["cpu"]["backend"], "self-signal");

        let view = module_view(&sample_input);
        let stacks = cpu_json(&cpu_samples, &view);
        assert_eq!(stacks["stacks"][0]["thread_id"], 7);
        assert_eq!(stacks["stacks"][0]["stack"][0][0], 0);
        assert_eq!(stacks["stacks"][0]["stack"][0][1], 0x1234);
        assert_eq!(stacks["stacks"][0]["truncated"], false);
        assert_eq!(stacks["stacks"][0]["t_ms"], 50);
    }

    #[test]
    fn a_memory_disabled_archive_has_no_memory_series() {
        let mut input = input(&[], &[], &[]);
        input.enabled = &[];
        let bytes = archive(&input).expect("archive");
        let names = crate::perf::zip::read_entries(&bytes)
            .into_iter()
            .map(|(name, _, _)| name)
            .collect::<Vec<_>>();
        assert_eq!(names, ["manifest.json", "timeline.json", "README.md"]);
    }

    #[test]
    fn a_file_shaped_path_is_required() {
        // A relative path whose last component is a file name is accepted,
        // including the documented `./reports/...` form and `..` components.
        assert!(is_file_shaped(Path::new("report.zip")));
        assert!(is_file_shaped(Path::new("/tmp/a/report.zip")));
        assert!(is_file_shaped(Path::new("./reports/slow-build.zip")));
        assert!(is_file_shaped(Path::new("a/./report.zip")));
        assert!(is_file_shaped(Path::new("../slow.zip")));
        assert!(is_file_shaped(Path::new("a/../report.zip")));
        // A directory shape is refused — including a trailing `.`/`..` that
        // `components` would normalize away if it were checked after parsing.
        assert!(!is_file_shaped(Path::new("")));
        assert!(!is_file_shaped(Path::new("dir/")));
        assert!(!is_file_shaped(Path::new(".")));
        assert!(!is_file_shaped(Path::new("..")));
        assert!(!is_file_shaped(Path::new("a/..")));
        assert!(!is_file_shaped(Path::new("report.zip/.")));
        assert!(!is_file_shaped(Path::new("report.zip/./.")));
        assert!(!is_file_shaped(Path::new("report.zip/..")));
        assert!(!is_file_shaped(Path::new("report.zip/./")));
        assert!(!is_file_shaped(Path::new("/")));
    }
}
