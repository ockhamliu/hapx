// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Hermetic tests for the capture contract.
//!
//! Every test owns a temporary directory, and the path-sensitive cases inject a
//! fixed clock and PID instead of reading the machine's. The suite covers the
//! success, boundary, failure and cleanup paths the issue asks for:
//!
//! * the CLI-level resolution rules (dedupe, canonical order, output shape);
//! * the default name's documented shape and its collision suffix;
//! * destination preflight (parent creation, existing file, unwritable parent);
//! * the report's schema, its stated gaps and the absence of paths;
//! * the exit-status table (business success/failure crossed with report
//!   success/failure);
//! * the interrupt state machine, both sources;
//! * the sample cap and the drop counter;
//! * atomic, non-overwriting publication and temporary-file cleanup.

use std::{fs, path::Path, sync::Arc};

use super::*;
use crate::{
    cli::{PerfArgs, PerfKind},
    perf::{
        report::{EndReason, EndState, SpanKind, SpanOutcome},
        time::{LocalStamp, civil_from_unix},
        zip::read_entries,
    },
};

/// A fixed local stamp: 2026-10-28T15:30:12.123+0800.
fn fixed_stamp() -> LocalStamp {
    let offset_seconds = 8 * 3_600;
    LocalStamp {
        civil: civil_from_unix(1_793_172_612 + i64::from(offset_seconds)),
        millis: 123,
        offset_seconds,
    }
}

/// A request that writes `kinds` to `output`.
fn request(output: &Path, kinds: &[PerfKind]) -> Request {
    Request {
        kinds: kinds.to_vec(),
        output: Some(output.to_path_buf()),
        startup_cwd: output.parent().unwrap_or(Path::new(".")).to_path_buf(),
    }
}

/// A plan for `request`, as `Session::start` would build it before preflight.
fn planned(request: &Request) -> Plan {
    plan(request).expect("the test request is capturable")
}

/// The custom report path a test request names.
fn report_path(request: &Request) -> &Path {
    request
        .output
        .as_deref()
        .expect("a test request names its report")
}

/// The archive's entries as `(name, text)`.
fn entries(path: &Path) -> Vec<(String, String)> {
    let bytes = fs::read(path).expect("the report archive exists");
    read_entries(&bytes)
        .into_iter()
        .map(|(name, data, _)| (name, String::from_utf8_lossy(&data).into_owned()))
        .collect()
}

/// The rendered `manifest.json` of a report on disk.
fn manifest_of(path: &Path) -> serde_json::Value {
    let entry = entries(path)
        .into_iter()
        .find(|(name, _)| name == "manifest.json")
        .expect("the archive carries manifest.json");
    serde_json::from_str(&entry.1).expect("manifest.json is JSON")
}

/// One request that is capturable, with a temporary destination.
fn memory_request(directory: &Path) -> Request {
    request(&directory.join("report.zip"), &[PerfKind::Memory])
}

#[test]
fn the_request_is_canonical_order_and_deduplicated() {
    let directory = tempfile::tempdir().unwrap();
    let args = PerfArgs {
        perf_record: Some(vec![
            PerfKind::Memory,
            PerfKind::Cpu,
            PerfKind::Memory,
            PerfKind::Cpu,
        ]),
        perf_output: None,
    };
    let request = Request::resolve(&args, directory.path())
        .unwrap()
        .expect("the flag is on");
    assert_eq!(request.kinds(), [PerfKind::Cpu, PerfKind::Memory]);
    assert_eq!(
        request
            .kinds()
            .iter()
            .map(|kind| kind.as_str())
            .collect::<Vec<_>>(),
        ["cpu", "memory"]
    );
}

#[test]
fn capture_is_off_without_the_flag() {
    let directory = tempfile::tempdir().unwrap();
    let request = Request::resolve(&PerfArgs::default(), directory.path()).unwrap();
    assert!(request.is_none());
}

#[test]
fn an_output_path_without_the_record_flag_is_a_usage_error() {
    let directory = tempfile::tempdir().unwrap();
    let args = PerfArgs {
        perf_record: None,
        perf_output: Some(directory.path().join("report.zip")),
    };
    let error = Request::resolve(&args, directory.path()).unwrap_err();
    assert!(error.to_string().contains("--perf-record"), "{error}");
}

#[test]
fn an_empty_kind_set_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let args = PerfArgs {
        perf_record: Some(Vec::new()),
        perf_output: None,
    };
    let error = Request::resolve(&args, directory.path()).unwrap_err();
    assert!(error.to_string().contains("at least one kind"), "{error}");
}

#[test]
fn the_output_contract_refuses_every_non_file_shape() {
    let directory = tempfile::tempdir().unwrap();
    let startup = directory.path();
    for (value, expected) in [
        ("", "empty value"),
        (".", "file path"),
        ("..", "file path"),
        ("reports/", "file path"),
        ("reports", ".zip"),
        ("report.txt", ".zip"),
        ("report", ".zip"),
    ] {
        let error = absolute_output_path(Path::new(value), startup).unwrap_err();
        assert!(
            error.to_string().contains(expected),
            "{value:?} -> {error}, expected {expected}"
        );
    }
}

#[test]
fn a_relative_output_path_resolves_against_the_startup_directory() {
    let directory = tempfile::tempdir().unwrap();
    let resolved = absolute_output_path(Path::new("reports/slow.zip"), directory.path()).unwrap();
    assert_eq!(resolved, directory.path().join("reports/slow.zip"));
    assert!(!resolved.exists(), "resolving creates nothing");

    // The documented example and the `..` form are ordinary relative paths.
    let documented = absolute_output_path(Path::new("./reports/slow-build.zip"), directory.path())
        .expect("the documented ./reports/... form is a file path");
    assert_eq!(
        documented,
        directory.path().join("./reports/slow-build.zip")
    );
    let parent = absolute_output_path(Path::new("../slow.zip"), directory.path())
        .expect("a .. component is a relative path, not a directory shape");
    assert_eq!(parent, directory.path().join("../slow.zip"));
    assert!(!documented.is_dir());
}

#[test]
fn a_directory_named_like_a_zip_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("trap.zip");
    fs::create_dir(&path).unwrap();
    let error = absolute_output_path(&path, directory.path()).unwrap_err();
    assert!(error.to_string().contains("directory"), "{error}");
}

#[test]
fn the_default_name_is_the_documented_shape_and_never_reuses_one() {
    let directory = tempfile::tempdir().unwrap();
    let stamp = fixed_stamp();
    let (first, base) = default_output_path(directory.path(), &stamp, 12_345).unwrap();
    assert_eq!(base, "hapx-perf-20261028T153012.123+0800-12345");
    assert_eq!(
        first.file_name().unwrap().to_string_lossy(),
        "hapx-perf-20261028T153012.123+0800-12345.zip"
    );
    fs::write(&first, b"taken").unwrap();
    let (second, _) = default_output_path(directory.path(), &stamp, 12_345).unwrap();
    assert_eq!(
        second.file_name().unwrap().to_string_lossy(),
        "hapx-perf-20261028T153012.123+0800-12345-1.zip"
    );
    // The first file is untouched: a name collision adds a suffix instead of
    // replacing a report the user may still need.
    assert_eq!(fs::read(&first).unwrap(), b"taken");
}

#[test]
fn a_name_collision_is_bounded() {
    let directory = tempfile::tempdir().unwrap();
    let stamp = fixed_stamp();
    for attempt in 0..DEFAULT_NAME_ATTEMPTS {
        let name = if attempt == 0 {
            "hapx-perf-20261028T153012.123+0800-1.zip".to_owned()
        } else {
            format!("hapx-perf-20261028T153012.123+0800-1-{attempt}.zip")
        };
        fs::write(directory.path().join(name), b"taken").unwrap();
    }
    let error = default_output_path(directory.path(), &stamp, 1).unwrap_err();
    assert!(error.to_string().contains("unused report name"), "{error}");
}

#[test]
fn preflight_creates_parents_and_leaves_no_probe_file() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("nested/deeper/report.zip");
    let request = request(&path, &[PerfKind::Memory]);
    preflight(&mut planned(&request)).unwrap();
    assert!(path.parent().unwrap().is_dir());
    let leftovers = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert!(
        leftovers.is_empty(),
        "probe files left behind: {leftovers:?}"
    );
}

#[test]
fn preflight_refuses_an_existing_file_and_a_directory() {
    let directory = tempfile::tempdir().unwrap();
    let existing = directory.path().join("report.zip");
    fs::write(&existing, b"mine").unwrap();
    let mut plan = planned(&request(&existing, &[PerfKind::Memory]));
    let error = preflight(&mut plan).unwrap_err();
    assert!(error.to_string().contains("never overwrites"), "{error}");
    assert_eq!(fs::read(&existing).unwrap(), b"mine");

    let directory_path = directory.path().join("reports.zip");
    fs::create_dir(&directory_path).unwrap();
    let mut plan = planned(&request(&directory_path, &[PerfKind::Memory]));
    let error = preflight(&mut plan).unwrap_err();
    assert!(error.to_string().contains("directory"), "{error}");
}

#[test]
fn preflight_reports_an_unwritable_destination_before_the_command_runs() {
    let directory = tempfile::tempdir().unwrap();
    // A parent that is a file cannot be a directory, on every platform and
    // whatever the process's privileges are.
    let blocker = directory.path().join("blocker");
    fs::write(&blocker, b"not a directory").unwrap();
    let mut plan = planned(&request(&blocker.join("report.zip"), &[PerfKind::Memory]));
    let error = preflight(&mut plan).unwrap_err();
    assert!(error.to_string().contains("cannot create"), "{error}");
}

#[test]
fn a_report_is_written_with_the_manifest_series_timeline_and_readme() {
    let directory = tempfile::tempdir().unwrap();
    let request = memory_request(directory.path());
    let session = Session::start(&request).expect("a memory capture starts");
    session.finish(Ok(())).expect("the report is written");

    let manifest = manifest_of(report_path(&request));
    assert_eq!(manifest["schema"], report::SCHEMA);
    assert_eq!(
        manifest["capture"]["requested"],
        serde_json::json!(["memory"])
    );
    assert_eq!(
        manifest["capture"]["enabled"],
        serde_json::json!(["memory"])
    );
    assert_eq!(manifest["capture"]["complete"], true);
    assert_eq!(manifest["end"]["reason"], "completed");
    assert_eq!(manifest["end"]["exit_code"], 0);
    assert!(manifest["end"]["signal"].is_null());
    assert_eq!(manifest["coverage"]["cpu_stacks"], false);
    assert_eq!(manifest["binary"]["digest"]["kind"], "build-identity");
    assert!(
        manifest["binary"]["content_digest"]["unavailable_reason"]
            .as_str()
            .unwrap()
            .contains("5.3 s")
    );

    let entries = entries(report_path(&request));
    let names = entries
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "manifest.json",
            "memory-samples.csv",
            "timeline.json",
            "README.md"
        ]
    );
    let csv = &entries[1].1;
    assert!(csv.contains("t_ms,rss_bytes,counted_heap_bytes,counted_heap_peak_bytes"));
    assert!(
        csv.lines().filter(|line| !line.starts_with('#')).count() >= 2,
        "a run shorter than one interval still gets a closing sample: {csv}"
    );
    let timeline: serde_json::Value = serde_json::from_str(&entries[2].1).unwrap();
    assert_eq!(timeline["schema"], report::SCHEMA);
    // The report itself never carries an absolute path.
    let manifest_text = &entries[0].1;
    let directory_text = directory.path().to_string_lossy().into_owned();
    assert!(
        !manifest_text.contains(&directory_text),
        "manifest leaks the output directory: {manifest_text}"
    );
}

/// Whether this Linux host can capture CPU stacks. A refusal is an honest
/// skip, not a pass: the reason is printed with the repository's skip marker.
#[cfg(target_os = "linux")]
fn linux_cpu_available() -> bool {
    match cpu::available() {
        Ok(_) => true,
        Err(reason) => {
            eprintln!("HAPX-SKIP: Linux CPU sampling is unavailable here: {reason}");
            false
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn the_report_carries_thread_stacks_module_identity_and_unwind_quality() {
    #[cfg(target_os = "linux")]
    if !linux_cpu_available() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let request = request(
        &directory.path().join("report.zip"),
        &[PerfKind::Cpu, PerfKind::Memory],
    );
    let session = Session::start(&request).expect("this host captures CPU stacks");
    // Let the sampler take a few ticks while this thread is busy, then finish.
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(160);
    let mut spin = 0u64;
    while std::time::Instant::now() < deadline {
        spin = spin.wrapping_add(1);
    }
    std::hint::black_box(spin);
    session.finish(Ok(())).unwrap();

    let manifest = manifest_of(report_path(&request));
    assert_eq!(
        manifest["capture"]["requested"],
        serde_json::json!(["cpu", "memory"])
    );
    assert_eq!(
        manifest["capture"]["enabled"],
        serde_json::json!(["cpu", "memory"])
    );
    assert_eq!(manifest["capture"]["complete"], true);
    assert_eq!(manifest["coverage"]["cpu_stacks"], true);
    assert_eq!(manifest["capture"]["cpu"]["unwind"], "frame-pointer");
    assert!(
        manifest["capture"]["cpu"]["backend"]
            .as_str()
            .is_some_and(|backend| !backend.is_empty()),
        "the manifest names the backend: {manifest}"
    );
    assert!(
        manifest["capture"]["cpu"]["samples"].as_u64().unwrap() > 0,
        "the sampler took at least one tick: {manifest}"
    );
    assert!(
        manifest["capture"]["cpu"]["frames"].as_u64().unwrap() > 0,
        "frames were captured"
    );
    // The main executable's identity is what the symbol archive is matched by:
    // a Mach-O UUID on macOS, an ELF build-id on Linux.
    let modules = manifest["capture"]["cpu"]["modules"].as_array().unwrap();
    assert!(!modules.is_empty());
    let hapx = modules
        .iter()
        .find(|module| module["file_name"] == "hapx" || module["file_name"] == "hapx-test")
        .or_else(|| modules.first())
        .expect("a module");
    #[cfg(target_os = "macos")]
    assert!(
        hapx["uuid"].as_str().is_some_and(|uuid| uuid.len() == 36),
        "the module carries a Mach-O UUID: {hapx}"
    );
    #[cfg(target_os = "linux")]
    assert!(
        hapx["build_id"]
            .as_str()
            .is_some_and(|build_id| build_id.len() >= 8),
        "the module carries an ELF build-id: {hapx}"
    );

    let entries = entries(report_path(&request));
    let cpu = entries
        .iter()
        .find(|(name, _)| name == "cpu-samples.json")
        .expect("cpu-samples.json is present");
    let value: serde_json::Value = serde_json::from_str(&cpu.1).unwrap();
    assert_eq!(value["schema"], report::SCHEMA);
    let stack = &value["stacks"][0]["stack"];
    assert!(
        stack.as_array().is_some_and(|frames| !frames.is_empty()),
        "a stack carries raw module offsets: {value}"
    );
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[test]
fn the_report_states_cpu_as_unsupported_instead_of_faking_it() {
    let directory = tempfile::tempdir().unwrap();
    let request = request(
        &directory.path().join("report.zip"),
        &[PerfKind::Cpu, PerfKind::Memory],
    );
    let error = Session::start(&request)
        .err()
        .expect("cpu has no backend on this platform");
    let text = format!("{error:#}");
    assert!(text.contains("did not run"), "{text}");
    assert!(
        text.contains("CPU stack sampling is implemented for macOS and Linux"),
        "{text}"
    );
    assert!(text.contains("--perf-record=memory"), "{text}");
    assert!(!request.output.as_deref().unwrap().exists());
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[test]
fn a_cpu_only_refusal_suggests_memory_when_memory_is_available() {
    let directory = tempfile::tempdir().unwrap();
    let request = request(&directory.path().join("report.zip"), &[PerfKind::Cpu]);
    let error = match plan_with(&request, || Err("no CPU backend on this target".to_owned())) {
        Ok(_) => panic!("the injected CPU probe is unavailable"),
        Err(error) => error,
    };
    let text = format!("{error:#}");
    assert!(text.contains("--perf-record=memory"), "{text}");
    assert!(!text.contains("no capability this build has"), "{text}");
}

/// Both Linux backends refused: the command must not run and no report may be
/// produced. The probe is injected because a host that refuses both samplers is
/// exactly the environment a normal test cannot create on demand.
#[cfg(target_os = "linux")]
#[test]
fn a_linux_capture_with_no_usable_backend_refuses_before_the_business_command() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let directory = tempfile::tempdir().unwrap();
    let request = request(
        &directory.path().join("report.zip"),
        &[PerfKind::Cpu, PerfKind::Memory],
    );
    let ran = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&ran);
    let error = capture_with(
        request.clone(),
        move || {
            flag.store(true, Ordering::SeqCst);
            Ok(())
        },
        || {
            Err(cpu::linux::refusal_message(
                "perf_event_open denied (EPERM)",
                "SIGRTMIN+2 delivery blocked",
            ))
        },
    )
    .expect_err("both backends refused");
    assert!(
        error.downcast_ref::<crate::output::UsageError>().is_some(),
        "the refusal is a usage error (exit 2): {error:#}"
    );
    let text = format!("{error:#}");
    assert!(text.contains("cannot be captured by this build"), "{text}");
    assert!(text.contains("did not run"), "{text}");
    assert!(text.contains("perf_event_open denied (EPERM)"), "{text}");
    assert!(text.contains("SIGRTMIN+2 delivery blocked"), "{text}");
    assert!(
        !ran.load(Ordering::SeqCst),
        "the business command must not run"
    );
    assert!(
        !report_path(&request).exists(),
        "a refused capture writes no report"
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn a_cpu_only_request_captures_stacks_without_a_memory_series() {
    #[cfg(target_os = "linux")]
    if !linux_cpu_available() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let request = request(&directory.path().join("report.zip"), &[PerfKind::Cpu]);
    let session = Session::start(&request).expect("cpu alone starts");
    std::thread::sleep(std::time::Duration::from_millis(120));
    session.finish(Ok(())).unwrap();
    let manifest = manifest_of(report_path(&request));
    assert_eq!(manifest["capture"]["enabled"], serde_json::json!(["cpu"]));
    let names: Vec<String> = entries(report_path(&request))
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert!(names.contains(&"cpu-samples.json".to_owned()));
    assert!(!names.contains(&"memory-samples.csv".to_owned()));
}

#[test]
fn a_default_name_collision_found_at_publish_time_adds_a_suffix() {
    let directory = tempfile::tempdir().unwrap();
    // A default-named request: the plan picks a free name, then another writer
    // claims it before the report is published.
    let request = Request {
        kinds: vec![PerfKind::Memory],
        output: None,
        startup_cwd: directory.path().to_path_buf(),
    };
    let session = Session::start(&request).unwrap();
    let planned_path = session.recorder.plan.output.clone();
    fs::write(&planned_path, b"claimed by another run").unwrap();
    session.finish(Ok(())).unwrap();
    let published = session_output(directory.path(), &planned_path);
    assert_ne!(published, planned_path, "the collision moved the report");
    assert_eq!(fs::read(&planned_path).unwrap(), b"claimed by another run");
    assert_eq!(manifest_of(&published)["end"]["reason"], "completed");
    // A successful retry leaves no scratch archive behind: the failed attempt's
    // `.part-*` is data this run no longer needs.
    let leftovers = fs::read_dir(directory.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".part-") || name.contains("probe"))
        .collect::<Vec<_>>();
    assert!(leftovers.is_empty(), "scratch files left: {leftovers:?}");
}

/// The one `hapx-perf-*.zip` a default-named run published, excluding the file
/// the test claimed first.
fn session_output(directory: &Path, claimed: &Path) -> std::path::PathBuf {
    let reports = fs::read_dir(directory)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path != claimed)
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("hapx-perf-"))
        })
        .collect::<Vec<_>>();
    assert_eq!(reports.len(), 1, "one default report: {reports:?}");
    reports.into_iter().next().unwrap()
}

#[test]
fn a_dot_prefixed_relative_path_writes_the_report() {
    let directory = tempfile::tempdir().unwrap();
    let request = request(
        &directory.path().join("./reports/slow-build.zip"),
        &[PerfKind::Memory],
    );
    let session = Session::start(&request).expect("the documented ./reports form is accepted");
    session.finish(Ok(())).unwrap();
    let path = request.output.as_deref().unwrap();
    assert!(path.is_file(), "{}", path.display());
    assert_eq!(manifest_of(path)["end"]["reason"], "completed");
}

/// A directory that exists but refuses new files is a preflight failure, not a
/// surprise after the command ran. Skipped for root, where the permission bits
/// do not deny anything.
#[cfg(unix)]
#[test]
fn a_read_only_directory_is_refused_by_preflight() {
    use std::os::unix::fs::PermissionsExt as _;
    // SAFETY: `geteuid` is a pure query of this process's effective user.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let locked = directory.path().join("locked");
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
    let mut plan = planned(&request(&locked.join("report.zip"), &[PerfKind::Memory]));
    let error = preflight(&mut plan).unwrap_err();
    let text = format!("{error:#}");
    assert!(
        text.contains("cannot be written in"),
        "a permission refusal names the directory: {text}"
    );
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[test]
fn a_request_with_no_capturable_kind_fails_before_anything_runs() {
    let directory = tempfile::tempdir().unwrap();
    let request = request(&directory.path().join("report.zip"), &[PerfKind::Cpu]);
    let error = Session::start(&request)
        .err()
        .expect("cpu alone is refused");
    let text = format!("{error:#}");
    assert!(text.contains("did not run"), "{text}");
    assert!(text.contains("--perf-record=memory"), "{text}");
    assert!(!report_path(&request).exists(), "no report is written");
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn a_cpu_only_request_is_accepted_where_a_backend_exists() {
    #[cfg(target_os = "linux")]
    if !linux_cpu_available() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let request = request(&directory.path().join("report.zip"), &[PerfKind::Cpu]);
    let session = Session::start(&request).expect("this host has a CPU backend");
    session.finish(Ok(())).expect("the report is written");
    assert!(report_path(&request).is_file());
}

#[test]
fn stages_and_external_tools_are_recorded_with_their_parent() {
    let directory = tempfile::tempdir().unwrap();
    let request = memory_request(directory.path());
    let session = Session::start(&request).unwrap();
    let recorder = Arc::clone(&session.recorder);
    let _active = ActiveCapture::install(Arc::clone(&recorder));

    let stage = begin_stage("command:build");
    let external = begin_external(&CommandSpec::new("/usr/bin/make").named("hvigor"));
    end_external(external, true);
    end_stage(stage, true);
    drop(_active);
    session.finish(Ok(())).unwrap();

    let entry = entries(report_path(&request))
        .into_iter()
        .find(|(name, _)| name == "timeline.json")
        .expect("timeline.json");
    let timeline: serde_json::Value = serde_json::from_str(&entry.1).unwrap();
    let spans = timeline["spans"].as_array().unwrap();
    assert_eq!(spans.len(), 2);
    assert_eq!(spans[0]["kind"], "stage");
    assert_eq!(spans[0]["name"], "command:build");
    assert_eq!(spans[0]["outcome"], "ok");
    assert_eq!(spans[1]["kind"], "external");
    assert_eq!(spans[1]["name"], "hvigor");
    assert_eq!(spans[1]["parent"], "command:build");
    assert_eq!(spans[1]["outcome"], "ok");
}

#[test]
fn an_external_tool_is_named_by_its_logical_name_never_its_arguments() {
    let spec = CommandSpec::new("/opt/dev/hvigor/bin/hvigor")
        .args(["--secret", "token=abc"])
        .named("hvigor");
    assert_eq!(external_label(&spec), "hvigor");
    let unnamed = CommandSpec::new("/opt/dev/ohpm/bin/ohpm").args(["--token", "abc"]);
    assert_eq!(external_label(&unnamed), "ohpm");
}

#[test]
fn a_command_still_running_at_the_interrupt_is_unfinished() {
    let directory = tempfile::tempdir().unwrap();
    let request = memory_request(directory.path());
    let session = Session::start(&request).unwrap();
    let recorder = Arc::clone(&session.recorder);
    let _active = ActiveCapture::install(Arc::clone(&recorder));
    let _stage = begin_stage("command:build").expect("active");
    recorder.note_interruption(Interruption::Signal);
    drop(_active);
    session.finish(Ok(())).unwrap();
    let entry = entries(report_path(&request))
        .into_iter()
        .find(|(name, _)| name == "timeline.json")
        .unwrap();
    let timeline: serde_json::Value = serde_json::from_str(&entry.1).unwrap();
    assert_eq!(timeline["spans"][0]["outcome"], "unfinished");
    assert_eq!(timeline["spans"][0]["kind"], "stage");
}

#[test]
fn a_signal_ends_the_report_as_interrupted_without_an_exit_code() {
    let directory = tempfile::tempdir().unwrap();
    let request = memory_request(directory.path());
    let session = Session::start(&request).unwrap();
    session.recorder.note_interruption(Interruption::Signal);
    session.finish(Ok(())).unwrap();
    let manifest = manifest_of(report_path(&request));
    assert_eq!(manifest["end"]["reason"], "interrupted");
    assert_eq!(manifest["end"]["signal"], "SIGINT");
    assert!(manifest["end"]["exit_code"].is_null());
}

#[test]
fn a_cooperative_interrupt_keeps_the_commands_own_exit_code() {
    let directory = tempfile::tempdir().unwrap();
    let request = memory_request(directory.path());
    let session = Session::start(&request).unwrap();
    session
        .recorder
        .note_interruption(Interruption::Cooperative);
    let business: Result<()> = Err(crate::output::UsageError("bad input".to_owned()).into());
    let error = session.finish(business).unwrap_err();
    assert!(error.to_string().contains("bad input"), "{error}");
    let manifest = manifest_of(report_path(&request));
    assert_eq!(manifest["end"]["reason"], "interrupted");
    assert_eq!(manifest["end"]["exit_code"], crate::output::EXIT_USAGE);
    assert!(manifest["end"]["signal"].is_null());
}

#[test]
fn a_business_failure_is_preserved_and_its_report_written() {
    let directory = tempfile::tempdir().unwrap();
    let request = memory_request(directory.path());
    let session = Session::start(&request).unwrap();
    let business: Result<()> = Err(anyhow::anyhow!("the tool exited 7"));
    let error = session.finish(business).unwrap_err();
    assert!(error.to_string().contains("exited 7"), "{error}");
    assert!(
        report_path(&request).exists(),
        "the report is still written"
    );
    let manifest = manifest_of(report_path(&request));
    assert_eq!(manifest["end"]["reason"], "business_error");
    assert_eq!(manifest["end"]["exit_code"], crate::output::EXIT_ERROR);
}

#[test]
fn a_usage_failure_is_reported_with_its_own_status() {
    let directory = tempfile::tempdir().unwrap();
    let request = memory_request(directory.path());
    let session = Session::start(&request).unwrap();
    let business: Result<()> = Err(crate::output::UsageError("no project".to_owned()).into());
    session.finish(business).unwrap_err();
    let manifest = manifest_of(report_path(&request));
    assert_eq!(manifest["end"]["exit_code"], crate::output::EXIT_USAGE);
}

#[test]
fn success_with_a_failed_report_is_non_zero() {
    let directory = tempfile::tempdir().unwrap();
    let nested = directory.path().join("gone");
    fs::create_dir(&nested).unwrap();
    let request = request(&nested.join("report.zip"), &[PerfKind::Memory]);
    let session = Session::start(&request).unwrap();
    // Remove the preflighted destination after capture started: the business
    // command succeeded, but the report cannot be published.
    fs::remove_dir_all(&nested).unwrap();
    let error = session.finish(Ok(())).unwrap_err();
    let text = format!("{error:#}");
    assert!(
        text.contains("performance report could not be written"),
        "{text}"
    );
    assert!(!report_path(&request).exists());
}

#[test]
fn a_failed_command_keeps_its_own_failure_even_when_the_report_fails() {
    let directory = tempfile::tempdir().unwrap();
    let nested = directory.path().join("gone");
    fs::create_dir(&nested).unwrap();
    let request = request(&nested.join("report.zip"), &[PerfKind::Memory]);
    let session = Session::start(&request).unwrap();
    fs::remove_dir_all(&nested).unwrap();
    let business: Result<()> = Err(anyhow::anyhow!("the tool exited 9"));
    let error = session.finish(business).unwrap_err();
    assert!(error.to_string().contains("exited 9"), "{error}");
}

#[test]
fn the_sample_cap_drops_instead_of_growing_the_report() {
    let directory = tempfile::tempdir().unwrap();
    let request = memory_request(directory.path());
    let mut plan = plan(&request).unwrap();
    // A two-sample cap, so the drop counter is observable without waiting.
    plan.max_samples = 2;
    let session = Session {
        recorder: Arc::new(Recorder::new(plan, None)),
        sampler: None,
        signals_installed: false,
        finished: false,
    };
    for _ in 0..5 {
        session.recorder.sample_now();
    }
    session.finish(Ok(())).unwrap();
    let manifest = manifest_of(report_path(&request));
    assert_eq!(manifest["capture"]["memory"]["samples"], 2);
    assert_eq!(manifest["capture"]["memory"]["dropped_samples"], 3);
    assert_eq!(manifest["capture"]["memory"]["max_samples"], 2);
}

#[test]
fn publication_is_atomic_and_refuses_to_overwrite() {
    let directory = tempfile::tempdir().unwrap();
    let final_path = directory.path().join("report.zip");
    report::publish(b"first", &final_path).unwrap();
    assert_eq!(fs::read(&final_path).unwrap(), b"first");
    let error = report::publish(b"second", &final_path).unwrap_err();
    assert!(error.to_string().contains("never overwritten"), "{error}");
    assert!(error.conflict, "the failure is a name conflict");
    assert_eq!(fs::read(&final_path).unwrap(), b"first");
    // A refused publication keeps the complete archive and names it, so the
    // report is recoverable instead of lost.
    let kept = error.temporary.as_deref().expect("the archive is kept");
    assert!(kept.is_file(), "{}", kept.display());
    assert_eq!(fs::read(kept).unwrap(), b"second");
    assert!(
        error.to_string().contains(&kept.display().to_string()),
        "the message names the recoverable data: {error}"
    );
}

#[test]
fn a_successful_publication_removes_its_temporary_file() {
    let directory = tempfile::tempdir().unwrap();
    let final_path = directory.path().join("report.zip");
    report::publish(b"only", &final_path).unwrap();
    assert_eq!(fs::read(&final_path).unwrap(), b"only");
    let leftovers = fs::read_dir(directory.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".part-") || name.contains("probe"))
        .collect::<Vec<_>>();
    assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
}

/// Two writers racing for one name: exactly one wins and the loser keeps its
/// archive. This is the real concurrency the sequential two-run test approximates.
#[test]
fn two_concurrent_publications_cannot_both_win() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("report.zip");
    let barrier = std::sync::Barrier::new(2);
    let results = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for payload in [&b"alpha"[..], &b"beta"[..]] {
            let path = path.clone();
            let barrier = &barrier;
            handles.push(scope.spawn(move || {
                barrier.wait();
                (payload, report::publish(payload, &path))
            }));
        }
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>()
    });
    let winners = results
        .iter()
        .filter(|(_, result)| result.is_ok())
        .collect::<Vec<_>>();
    assert_eq!(winners.len(), 1, "exactly one publication wins");
    let loser = results
        .iter()
        .find(|(_, result)| result.is_err())
        .expect("one publication loses");
    assert!(loser.1.as_ref().unwrap_err().conflict);
    assert_eq!(fs::read(&path).unwrap(), *winners[0].0);
    let kept = loser
        .1
        .as_ref()
        .unwrap_err()
        .temporary
        .as_deref()
        .expect("the loser keeps its archive");
    assert_eq!(fs::read(kept).unwrap(), *loser.0);
}

#[test]
fn an_unicode_and_space_path_round_trips() {
    let directory = tempfile::tempdir().unwrap();
    let nested = directory.path().join("报告 目录");
    fs::create_dir(&nested).unwrap();
    let request = request(&nested.join("慢 构建.zip"), &[PerfKind::Memory]);
    let session = Session::start(&request).unwrap();
    session.finish(Ok(())).unwrap();
    let names = entries(report_path(&request))
        .into_iter()
        .map(|(name, _)| name)
        .collect::<Vec<_>>();
    assert_eq!(names.len(), 4);
}

#[test]
fn the_plan_states_the_interval_and_the_cap() {
    let directory = tempfile::tempdir().unwrap();
    let plan = plan(&memory_request(directory.path())).unwrap();
    assert_eq!(plan.interval, memory::SAMPLE_INTERVAL);
    assert_eq!(plan.max_samples, memory::MAX_SAMPLES);
    assert!(plan.complete());
    assert_eq!(plan.completeness(), "complete");
}

#[test]
fn the_incompleteness_phrase_names_the_missing_kind() {
    // Plan refuses an unavailable kind before the command runs, so this phrase
    // is only reachable through a plan built by hand; the test pins its text.
    let directory = tempfile::tempdir().unwrap();
    let mut plan = plan(&memory_request(directory.path())).unwrap();
    plan.requested = vec![PerfKind::Cpu, PerfKind::Memory];
    plan.unsupported = vec![report::Unsupported {
        kind: PerfKind::Cpu,
        reason: "no backend here".to_owned(),
    }];
    assert!(!plan.complete());
    let phrase = plan.completeness();
    assert!(phrase.contains("cpu"), "{phrase}");
    assert!(phrase.contains("incomplete"), "{phrase}");
}

#[test]
fn the_target_triple_is_pinned_for_the_supported_platforms() {
    let target = target();
    assert!(!target.arch.is_empty());
    assert!(!target.os.is_empty());
    if cfg!(any(
        target_os = "macos",
        target_os = "linux",
        target_os = "windows"
    )) {
        assert!(target.triple.is_some(), "{target:?}");
    }
}

#[test]
fn the_binary_identity_names_this_executable_without_its_path() {
    let identity = binary_identity().expect("the test binary is readable");
    assert!(identity.size_bytes > 0);
    assert!(!identity.file_name.contains('/'), "{}", identity.file_name);
    assert!(!identity.file_name.contains('\\'), "{}", identity.file_name);
}

#[test]
fn a_memory_capture_starts_its_sampler_and_writes_every_document() {
    let directory = tempfile::tempdir().unwrap();
    let request = request(&directory.path().join("report.zip"), &[PerfKind::Memory]);
    let session = Session::start(&request).unwrap();
    assert!(session.sampler.is_some(), "memory starts a sampler");
    session.finish(Ok(())).unwrap();
    assert_eq!(entries(report_path(&request)).len(), 4);
}

#[test]
fn a_session_that_is_dropped_cleans_up_the_sampler_thread() {
    let directory = tempfile::tempdir().unwrap();
    let request = memory_request(directory.path());
    let session = Session::start(&request).unwrap();
    let stopped = Arc::clone(&session.recorder);
    drop(session);
    assert!(
        stopped.stopped.load(std::sync::atomic::Ordering::Acquire),
        "dropping a session stops its sampler"
    );
    assert!(
        !report_path(&request).exists(),
        "an unfinished run writes nothing"
    );
}

#[test]
fn spans_of_both_kinds_are_ordered_by_their_start() {
    let directory = tempfile::tempdir().unwrap();
    let request = memory_request(directory.path());
    let session = Session::start(&request).unwrap();
    let recorder = Arc::clone(&session.recorder);
    let stage = recorder.begin_stage("command:build");
    let external = recorder.begin_external("hvigor");
    recorder.end_external(external, true);
    recorder.end_stage(stage, true);
    session.finish(Ok(())).unwrap();
    let entry = entries(report_path(&request))
        .into_iter()
        .find(|(name, _)| name == "timeline.json")
        .unwrap();
    let timeline: serde_json::Value = serde_json::from_str(&entry.1).unwrap();
    assert_eq!(timeline["spans"][0]["kind"], "stage");
    assert_eq!(timeline["spans"][1]["kind"], "external");
    assert!(timeline["spans"][1]["duration_ms"].as_u64().unwrap() <= 5_000);
    assert_eq!(EndReason::Completed.as_str(), "completed");
    assert_eq!(SpanKind::External.as_str(), "external");
    assert_eq!(SpanOutcome::Failed.as_str(), "failed");
    assert_eq!(
        EndState {
            reason: EndReason::Completed,
            exit_code: Some(0),
            signal: None
        }
        .exit_code,
        Some(0)
    );
}

#[test]
fn the_wall_clock_start_is_recorded_as_utc() {
    let directory = tempfile::tempdir().unwrap();
    let request = memory_request(directory.path());
    let session = Session::start(&request).unwrap();
    session.finish(Ok(())).unwrap();
    let manifest = manifest_of(report_path(&request));
    let start = manifest["timing"]["wall_clock_start"].as_str().unwrap();
    assert!(start.ends_with('Z'), "{start}");
    assert_eq!(start.len(), 24, "{start}");
}
