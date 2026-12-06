// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The reference-machine identity of a measured run.
//!
//! A latency number without the machine that produced it cannot be compared.
//! The CLI loads an explicitly supplied reference-machine declaration as plain
//! data, probes the live host, and records a field-by-field match. Nothing is operator
//! reported: a field the probe cannot read is `unavailable`, never assumed, and
//! a missing profile or a mismatched host is recorded with its reason instead
//! of being silently accepted.
//!
//! The profile's `build.profile` is compared with the profile of the measured
//! server binary, not with the recorder: `hapx debug` itself exists only in a
//! debug build, while a reference measurement requires a release server.

use std::path::PathBuf;
use std::process::Command;

use serde::{Deserialize, Serialize};

/// The committed profile schema name.
pub const PROFILE_SCHEMA: &str = "hapx/reference-machine";
/// The committed profile schema version.
pub const PROFILE_VERSION: u32 = 1;
/// The committed machine declaration, as far as a black-box recorder checks it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MachineProfile {
    pub schema: String,
    pub version: u32,
    pub id: String,
    pub declared_at: String,
    pub declared_by: String,
    pub machine: MachineFacts,
    pub power: PowerFacts,
    pub build: BuildFacts,
    pub editor: EditorFacts,
    pub measurement: MeasurementFacts,
}

/// The machine facts a reference run is bound to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MachineFacts {
    pub model: String,
    pub cpu: String,
    pub os: String,
    pub os_version: String,
    pub arch: String,
    pub memory_bytes: u64,
    pub cpus: usize,
    /// Declared, not probed: the recorder cannot see a cgroup or affinity mask.
    pub cpu_concurrency: String,
}

/// The power/thermal declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PowerFacts {
    pub supply: String,
    pub notes: String,
}

/// The build identity a reference run requires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildFacts {
    pub profile: String,
    pub harness_sha_at_declaration: String,
    pub notes: String,
}

/// The editor/extension declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditorFacts {
    pub applicability: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension: Option<String>,
    #[serde(default)]
    pub owner_issues: Vec<u32>,
    pub notes: String,
}

/// The measurement mode a reference run requires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasurementFacts {
    pub cache_index_mode: String,
    pub sdk_config_mode: String,
}

/// What the caller resolved about the reference profile.
#[derive(Debug, Clone, PartialEq)]
pub struct ReferenceMachineInput {
    /// `None` when no profile was supplied and none was found.
    pub path: Option<PathBuf>,
    pub sha256: Option<String>,
    /// `None` when the profile could not be read or parsed; `load_error` says why.
    pub profile: Option<Box<MachineProfile>>,
    pub load_error: Option<String>,
}

impl ReferenceMachineInput {
    /// Nothing was supplied or found.
    pub fn not_configured(reason: impl Into<String>) -> Self {
        Self {
            path: None,
            sha256: None,
            profile: None,
            load_error: Some(reason.into()),
        }
    }
}

/// What the live host reports. A field the probe cannot read stays `None`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostFacts {
    pub model: Option<String>,
    pub cpu: Option<String>,
    pub os: String,
    pub os_version: Option<String>,
    pub arch: String,
    pub memory_bytes: Option<u64>,
    pub cpus: Option<usize>,
    pub power_supply: Option<String>,
    pub probe: String,
}

impl HostFacts {
    /// Probe the live host. The probe is macOS-specific (`sysctl`, `sw_vers`,
    /// `pmset`); on another platform the fields stay `None` and the verifier
    /// reports named `unavailable` fields instead of guessing.
    pub fn probe() -> HostFacts {
        let os = std::env::consts::OS.to_owned();
        let mut facts = HostFacts {
            os,
            arch: std::env::consts::ARCH.to_owned(),
            probe: "std::env::consts; sysctl, sw_vers, pmset (macOS)".to_owned(),
            ..HostFacts::default()
        };
        if facts.os != "macos" {
            facts.probe = format!(
                "std::env::consts only: the host probe is macOS-specific, running on {}",
                facts.os
            );
            return facts;
        }
        facts.model = command_stdout("sysctl", &["-n", "hw.model"]);
        facts.cpu = command_stdout("sysctl", &["-n", "machdep.cpu.brand_string"]);
        facts.os_version = command_stdout("sw_vers", &["-productVersion"]);
        facts.memory_bytes = command_stdout("sysctl", &["-n", "hw.memsize"])
            .and_then(|value| value.trim().parse::<u64>().ok());
        facts.cpus = command_stdout("sysctl", &["-n", "hw.logicalcpu"])
            .and_then(|value| value.trim().parse::<usize>().ok())
            .or_else(|| {
                std::thread::available_parallelism()
                    .ok()
                    .map(std::num::NonZeroUsize::get)
            });
        facts.power_supply = command_stdout("pmset", &["-g", "batt"]).map(|value| {
            if value.contains("AC Power") {
                "ac".to_owned()
            } else if value.contains("Battery Power") {
                "battery".to_owned()
            } else {
                "unknown".to_owned()
            }
        });
        facts
    }
}

/// The build identity of the binaries the run actually measured.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildObservation {
    /// `debug`/`release` of the native server binary, or why it is unknown.
    pub measured_profile: Option<String>,
    pub measured_version: Option<String>,
    pub measured_sha256: Option<String>,
    pub official_sha256: Option<String>,
}

/// The recorded reference-machine identity of one run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineIdentity {
    /// `matched`, `mismatched`, `unavailable` or `not_configured`.
    ///
    /// `unavailable` also covers a host match whose measured build profile
    /// could not be observed (an official-only run starts no native server);
    /// that is not a mismatch and must not be folded into `mismatched`.
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<ProfileIdentity>,
    /// One named comparison per declared fact; nothing is folded into a boolean.
    pub checks: Vec<FieldCheck>,
    pub build: BuildCheck,
    pub editor: EditorCheck,
    pub measurement: MeasurementCheck,
    pub probe: String,
    pub notes: Vec<String>,
}

/// The loaded profile identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileIdentity {
    pub path: PathBuf,
    pub sha256: String,
    pub id: String,
    pub declared_at: String,
    pub declared_by: String,
}

/// One declared field against the live host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FieldCheck {
    /// `machine` or `power`.
    pub scope: String,
    pub field: String,
    pub declared: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed: Option<String>,
    /// `match`, `mismatch`, `unavailable` or `declared` (not probed).
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// The required build profile against the measured server binary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildCheck {
    pub required: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub measured: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub measured_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub measured_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub official_sha256: Option<String>,
    /// `match`, `mismatch`, or `unavailable` (not measured, e.g. no native
    /// backend was started).
    pub status: String,
    pub note: String,
}

/// The declared editor applicability, recorded but not verifiable here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditorCheck {
    pub applicability: String,
    pub owner_issues: Vec<u32>,
    pub notes: String,
}

/// The declared measurement modes; the run header records what it actually did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeasurementCheck {
    pub cache_index_mode: String,
    pub sdk_config_mode: String,
    pub notes: Vec<String>,
}

/// Build the recorded identity. Pure, so a hermetic test can inject host facts.
pub fn identity(
    input: Option<&ReferenceMachineInput>,
    host: &HostFacts,
    build: &BuildObservation,
) -> MachineIdentity {
    let mut notes = Vec::new();
    let Some(input) = input else {
        return not_configured("no reference profile was supplied");
    };
    let Some(profile) = &input.profile else {
        let reason = input
            .load_error
            .clone()
            .unwrap_or_else(|| "the reference profile was not loaded".to_owned());
        return not_configured(reason);
    };
    let mut checks = Vec::new();
    let machine = &profile.machine;
    push_check(
        &mut checks,
        "machine",
        "model",
        &machine.model,
        host.model.as_deref(),
        true,
    );
    push_check(
        &mut checks,
        "machine",
        "cpu",
        &machine.cpu,
        host.cpu.as_deref(),
        true,
    );
    push_check(
        &mut checks,
        "machine",
        "os",
        &machine.os,
        Some(&host.os),
        true,
    );
    push_check(
        &mut checks,
        "machine",
        "os_version",
        &machine.os_version,
        host.os_version.as_deref(),
        true,
    );
    push_check(
        &mut checks,
        "machine",
        "arch",
        &machine.arch,
        Some(&host.arch),
        true,
    );
    push_check(
        &mut checks,
        "machine",
        "memory_bytes",
        &machine.memory_bytes.to_string(),
        host.memory_bytes.map(|value| value.to_string()).as_deref(),
        true,
    );
    push_check(
        &mut checks,
        "machine",
        "cpus",
        &machine.cpus.to_string(),
        host.cpus.map(|value| value.to_string()).as_deref(),
        true,
    );
    checks.push(FieldCheck {
        scope: "machine".to_owned(),
        field: "cpu_concurrency".to_owned(),
        declared: machine.cpu_concurrency.clone(),
        observed: None,
        status: "declared".to_owned(),
        detail: Some(
            "declared concurrency policy; the recorder cannot probe a cgroup or affinity mask"
                .to_owned(),
        ),
    });
    push_check(
        &mut checks,
        "power",
        "supply",
        &profile.power.supply,
        host.power_supply.as_deref(),
        true,
    );
    checks.push(FieldCheck {
        scope: "power".to_owned(),
        field: "notes".to_owned(),
        declared: profile.power.notes.clone(),
        observed: None,
        status: "declared".to_owned(),
        detail: Some(
            "operator declaration; thermal pressure is not instrumented per run".to_owned(),
        ),
    });

    let mut status = if checks.iter().any(|check| check.status == "unavailable") {
        "unavailable"
    } else if checks.iter().any(|check| check.status == "mismatch") {
        "mismatched"
    } else {
        "matched"
    }
    .to_owned();
    for check in &checks {
        match check.status.as_str() {
            "mismatch" => notes.push(format!(
                "{}.{} declared {} but the host reports {}",
                check.scope,
                check.field,
                check.declared,
                check.observed.as_deref().unwrap_or("nothing")
            )),
            "unavailable" => notes.push(format!(
                "{}.{} could not be probed on this host",
                check.scope, check.field
            )),
            _ => {}
        }
    }

    let build_status = match build.measured_profile.as_deref() {
        Some(measured) if measured == profile.build.profile => "match",
        Some(_) => "mismatch",
        None => "unavailable",
    };
    if build_status == "mismatch" {
        notes.push(format!(
            "the measured server binary reports profile {} but {} requires {}; the recorder itself \
             is a debug build because `hapx debug` is debug-only",
            build.measured_profile.as_deref().unwrap_or("unknown"),
            profile.id,
            profile.build.profile
        ));
    }
    if build_status == "unavailable" {
        notes.push(format!(
            "the measured server binary's build profile was not measured, so {} requiring {} is \
             unverified; an unmeasured build is not a mismatch (an official-only run starts no \
             native server)",
            profile.id, profile.build.profile
        ));
    }
    if status == "matched" {
        // A build mismatch is a separate fact from a machine mismatch: the
        // machine facts can match while the measured binary is not a release
        // build. An unmeasured build is not a mismatch: collapsing it into
        // `mismatched` would tell a matrix reader the reference machine was
        // wrong.
        status = match build_status {
            "match" => "matched",
            "mismatch" => "mismatched",
            _ => "unavailable",
        }
        .to_owned();
    }
    MachineIdentity {
        status,
        profile: Some(ProfileIdentity {
            path: input.path.clone().unwrap_or_default(),
            sha256: input.sha256.clone().unwrap_or_default(),
            id: profile.id.clone(),
            declared_at: profile.declared_at.clone(),
            declared_by: profile.declared_by.clone(),
        }),
        checks,
        build: BuildCheck {
            required: profile.build.profile.clone(),
            measured: build.measured_profile.clone(),
            measured_version: build.measured_version.clone(),
            measured_sha256: build.measured_sha256.clone(),
            official_sha256: build.official_sha256.clone(),
            status: build_status.to_owned(),
            note: profile.build.notes.clone(),
        },
        editor: EditorCheck {
            applicability: profile.editor.applicability.clone(),
            owner_issues: profile.editor.owner_issues.clone(),
            notes: profile.editor.notes.clone(),
        },
        measurement: MeasurementCheck {
            cache_index_mode: profile.measurement.cache_index_mode.clone(),
            sdk_config_mode: profile.measurement.sdk_config_mode.clone(),
            notes: vec![
                "recorded modes are declarations; the run header's backends/plan record what the \
                 invocation actually started"
                    .to_owned(),
            ],
        },
        probe: host.probe.clone(),
        notes,
    }
}

fn not_configured(reason: impl Into<String>) -> MachineIdentity {
    let reason = reason.into();
    MachineIdentity {
        status: "not_configured".to_owned(),
        profile: None,
        checks: Vec::new(),
        build: BuildCheck {
            required: String::new(),
            measured: None,
            measured_version: None,
            measured_sha256: None,
            official_sha256: None,
            status: "not_evaluated".to_owned(),
            note: reason.clone(),
        },
        editor: EditorCheck {
            applicability: String::new(),
            owner_issues: Vec::new(),
            notes: String::new(),
        },
        measurement: MeasurementCheck {
            cache_index_mode: String::new(),
            sdk_config_mode: String::new(),
            notes: Vec::new(),
        },
        probe: String::new(),
        notes: vec![reason],
    }
}

fn push_check(
    checks: &mut Vec<FieldCheck>,
    scope: &str,
    field: &str,
    declared: &str,
    observed: Option<&str>,
    _must_match: bool,
) {
    let status = match observed {
        None => "unavailable",
        Some(observed) if observed == declared => "match",
        Some(_) => "mismatch",
    };
    checks.push(FieldCheck {
        scope: scope.to_owned(),
        field: field.to_owned(),
        declared: declared.to_owned(),
        observed: observed.map(str::to_owned),
        status: status.to_owned(),
        detail: None,
    });
}

fn command_stdout(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> MachineProfile {
        MachineProfile {
            schema: PROFILE_SCHEMA.to_owned(),
            version: PROFILE_VERSION,
            id: "test-machine".to_owned(),
            declared_at: "2026-11-04".to_owned(),
            declared_by: "tester".to_owned(),
            machine: MachineFacts {
                model: "ExampleModel".to_owned(),
                cpu: "Example CPU".to_owned(),
                os: "macos".to_owned(),
                os_version: "27.0.1".to_owned(),
                arch: "aarch64".to_owned(),
                memory_bytes: 34_359_738_368,
                cpus: 10,
                cpu_concurrency: "all 10 logical CPUs".to_owned(),
            },
            power: PowerFacts {
                supply: "ac".to_owned(),
                notes: "AC attached".to_owned(),
            },
            build: BuildFacts {
                profile: "release".to_owned(),
                harness_sha_at_declaration: "abc".to_owned(),
                notes: "release recorder and server".to_owned(),
            },
            editor: EditorFacts {
                applicability: "not_applicable".to_owned(),
                name: None,
                version: None,
                extension: None,
                owner_issues: vec![90, 25],
                notes: "protocol harness".to_owned(),
            },
            measurement: MeasurementFacts {
                cache_index_mode: "fresh caches".to_owned(),
                sdk_config_mode: "hermetic".to_owned(),
            },
        }
    }

    fn host() -> HostFacts {
        HostFacts {
            model: Some("ExampleModel".to_owned()),
            cpu: Some("Example CPU".to_owned()),
            os: "macos".to_owned(),
            os_version: Some("27.0.1".to_owned()),
            arch: "aarch64".to_owned(),
            memory_bytes: Some(34_359_738_368),
            cpus: Some(10),
            power_supply: Some("ac".to_owned()),
            probe: "test probe".to_owned(),
        }
    }

    fn input(profile: MachineProfile) -> ReferenceMachineInput {
        ReferenceMachineInput {
            path: Some(PathBuf::from("/private/reference-machine.toml")),
            sha256: Some("f".repeat(64)),
            profile: Some(Box::new(profile)),
            load_error: None,
        }
    }

    fn build(profile: &str) -> BuildObservation {
        BuildObservation {
            measured_profile: Some(profile.to_owned()),
            measured_version: Some("hapx 0.0.1".to_owned()),
            measured_sha256: Some("a".repeat(64)),
            official_sha256: None,
        }
    }

    #[test]
    fn a_matching_host_and_release_server_is_matched_field_by_field() {
        let identity = identity(Some(&input(profile())), &host(), &build("release"));
        assert_eq!(identity.status, "matched");
        assert_eq!(identity.build.status, "match");
        assert_eq!(identity.profile.as_ref().unwrap().id, "test-machine");
        assert_eq!(identity.checks.len(), 10);
        assert!(
            identity
                .checks
                .iter()
                .any(|check| check.field == "cpu_concurrency" && check.status == "declared")
        );
    }

    #[test]
    fn a_debug_server_and_a_different_host_are_recorded_not_folded_in() {
        let mut host = host();
        host.cpus = Some(8);
        host.os_version = Some("26.0".to_owned());
        let identity = identity(Some(&input(profile())), &host, &build("debug"));
        assert_eq!(identity.status, "mismatched");
        assert_eq!(identity.build.status, "mismatch");
        let mismatched: Vec<&str> = identity
            .checks
            .iter()
            .filter(|check| check.status == "mismatch")
            .map(|check| check.field.as_str())
            .collect();
        assert_eq!(mismatched, ["os_version", "cpus"]);
        assert!(identity.notes.iter().any(|note| note.contains("release")));
    }

    #[test]
    fn an_unmeasured_build_is_unavailable_not_mismatched() {
        // An official-only run starts no native server, so no measured build
        // profile exists. That is "not measured", not "wrong": a matrix reader
        // must not read it as a reference-machine mismatch.
        let observation = BuildObservation::default();
        let unmeasured = identity(Some(&input(profile())), &host(), &observation);
        assert_eq!(unmeasured.status, "unavailable");
        assert_eq!(unmeasured.build.status, "unavailable");
        assert!(unmeasured.build.measured.is_none());
        assert!(
            unmeasured
                .checks
                .iter()
                .all(|check| check.status != "mismatch")
        );
        assert!(
            unmeasured
                .notes
                .iter()
                .any(|note| note.contains("was not measured") && note.contains("not a mismatch")),
            "{:?}",
            unmeasured.notes
        );
        assert!(
            unmeasured
                .notes
                .iter()
                .all(|note| !note.contains("reports profile unknown")),
            "{:?}",
            unmeasured.notes
        );

        // A real machine mismatch still wins over the unmeasured build.
        let mut host = host();
        host.cpus = Some(8);
        let mixed = identity(Some(&input(profile())), &host, &observation);
        assert_eq!(mixed.status, "mismatched");
        assert_eq!(mixed.build.status, "unavailable");
    }

    #[test]
    fn unreadable_host_facts_are_unavailable_not_assumed() {
        let host = HostFacts {
            os: "linux".to_owned(),
            arch: "x86_64".to_owned(),
            probe: "no macOS probe".to_owned(),
            ..HostFacts::default()
        };
        let identity = identity(Some(&input(profile())), &host, &build("release"));
        // os/arch come from std::env::consts even without the macOS probe, so
        // those two are a real mismatch; every unprobed field stays unavailable.
        assert_eq!(identity.status, "unavailable");
        let unavailable: Vec<&str> = identity
            .checks
            .iter()
            .filter(|check| check.status == "unavailable")
            .map(|check| check.field.as_str())
            .collect();
        for field in [
            "model",
            "cpu",
            "os_version",
            "memory_bytes",
            "cpus",
            "supply",
        ] {
            assert!(unavailable.contains(&field), "{field} was not unavailable");
        }
        assert!(
            identity
                .notes
                .iter()
                .any(|note| note.contains("could not be probed"))
        );
    }

    #[test]
    fn a_missing_profile_is_not_configured_with_its_reason() {
        let identity = identity(
            Some(&ReferenceMachineInput::not_configured(
                "no profile at /nope",
            )),
            &host(),
            &build("release"),
        );
        assert_eq!(identity.status, "not_configured");
        assert!(identity.notes[0].contains("no profile at /nope"));
        assert!(identity.profile.is_none());
    }
}
