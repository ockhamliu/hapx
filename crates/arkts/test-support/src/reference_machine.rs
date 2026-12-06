//! The explicit reference-machine profile and the check that binds a run to it.
//!
//! `--reference-machine` used to be an operator-reported boolean: the report
//! recorded the flag and nothing compared it with the host, so a busy laptop with
//! a debug binary could freeze a header. This module makes the claim auditable.
//! A reviewed profile supplied explicitly by a private CI job or a local
//! benchmark operator declares the machine facts
//! (model, CPU, OS/arch, RAM, CPU count and concurrency policy), the power and
//! thermal context, the required build profile, the editor applicability, and
//! the measurement mode. The harness probes the live host and refuses the run
//! with a non-zero, field-by-field diagnostic instead of trusting the flag.
//!
//! The escape hatch is explicit, never silent: record the facts of a genuinely
//! different machine with `--record-reference-profile PATH`, review and commit
//! the file, then pass `--reference-profile PATH`. The recorder writes
//! `declared_by = "UNREVIEWED…"`, which [`MachineProfile::verify`] refuses, so a
//! recorded file cannot become a reference claim without a human edit.
//!
//! The profile pins facts that are stable across harness commits. It does not
//! pin the run's own commit or the corpus SDK/config hash: those change per run
//! and are recorded in the report's [`crate::interaction_slo::Identity`]
//! (`release_sha`, `build_identity`, `sdk_config_hash`, `workload_version`).
//!
//! Both build identities are checked, not just the harness's: the measured
//! binary reports its own profile in `--version` (`hapx 0.0.1 (release)`), and
//! a release harness pointed at a debug server is refused ([`MeasuredBinary`]).
//!
//! # Platform
//!
//! The host probe uses macOS commands (`sysctl`, `sw_vers`, `pmset`), so a
//! verified reference run is de facto macOS-only today. On another platform the
//! probe returns `None` and [`MachineProfile::verify`] refuses with named
//! fields; it never assumes the facts. Recording a new profile is likewise
//! meaningful only where those facts can be read.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// The profile schema name.
pub const PROFILE_SCHEMA: &str = "hapx/reference-machine";
/// The profile schema version.
pub const PROFILE_VERSION: u32 = 1;
/// The literal marker the recorder writes into `declared_by`. A profile that
/// still carries it has not been reviewed and cannot verify.
pub const UNREVIEWED_MARKER: &str = "UNREVIEWED";
/// The cache/index mode a reference run declares and the harness enforces.
pub const CACHE_INDEX_MODE: &str =
    "default production caches; fresh HAPX_CACHE_DIR and HAPX_STATE_DIR per run";
/// The SDK/config mode a reference run declares and the harness enforces.
pub const SDK_CONFIG_MODE: &str = "hermetic versioned corpus SDK declarations installed into the \
     session toolchain; the exact SDK/config hash is recorded per run from the corpus manifest";

/// The committed machine declaration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MachineProfile {
    /// [`PROFILE_SCHEMA`].
    pub schema: String,
    /// [`PROFILE_VERSION`].
    pub version: u32,
    /// A short stable identifier, unique among committed profiles.
    pub id: String,
    /// The date the declaration was made/reviewed, `YYYY-MM-DD`.
    pub declared_at: String,
    /// The account that authored/reviewed this declaration. A recorder
    /// writes [`UNREVIEWED_MARKER`].
    pub declared_by: String,
    /// The machine facts the host probe is compared with.
    pub machine: Machine,
    /// The power/thermal context. `supply` is checked; the note is the
    /// operator's declaration.
    pub power: Power,
    /// The required build identity.
    pub build: Build,
    /// The editor/extension applicability.
    pub editor: Editor,
    /// The measurement mode.
    pub measurement: Measurement,
}

/// The machine facts a reference run is bound to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Machine {
    /// `hw.model` on macOS, e.g. `ExampleModel`.
    pub model: String,
    /// The CPU brand string, e.g. `Example CPU`.
    pub cpu: String,
    /// `std::env::consts::OS`, e.g. `macos`.
    pub os: String,
    /// The OS product version, e.g. `27.0.1`.
    pub os_version: String,
    /// `std::env::consts::ARCH`, e.g. `aarch64`.
    pub arch: String,
    /// Total physical memory in bytes, compared exactly.
    pub memory_bytes: u64,
    /// Logical CPUs, compared exactly.
    pub cpus: usize,
    /// How CPU concurrency is constrained for the run. Declared, not probed:
    /// the harness cannot see a cgroup or an affinity mask.
    pub cpu_concurrency: String,
}

/// The power/thermal declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Power {
    /// `ac`, `battery` or `unknown`; compared with `pmset -g batt`.
    pub supply: String,
    /// Thermal/performance observations the probe cannot see.
    pub notes: String,
}

/// The build identity a reference run requires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Build {
    /// `release` or `debug`; compared with the harness's own build profile.
    pub profile: String,
    /// The harness commit the declaration was authored against, as audit
    /// context. Not compared: a profile outlives a commit, and the run's own SHA
    /// is reported in `release_sha`; a difference is a warning.
    pub harness_sha_at_declaration: String,
    /// Free-text build notes (the measured binary and the harness profile).
    pub notes: String,
}

/// The editor/extension declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Editor {
    /// `not_applicable` for this protocol harness, or `declared` (refused: the
    /// harness has no editor to verify; real UI timing is /).
    pub applicability: String,
    /// The editor name, only for `declared`.
    pub name: Option<String>,
    /// The editor version, only for `declared`.
    pub version: Option<String>,
    /// The extension identity, only for `declared`.
    pub extension: Option<String>,
    /// The issues that own the measurement this profile cannot make.
    pub owner_issues: Vec<u32>,
    /// Why the editor is not part of this run.
    pub notes: String,
}

/// The measurement mode a reference run requires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Measurement {
    /// [`CACHE_INDEX_MODE`], compared exactly.
    pub cache_index_mode: String,
    /// [`SDK_CONFIG_MODE`], compared exactly.
    pub sdk_config_mode: String,
}

/// What the live host reports. Every field is optional so a platform that
/// cannot answer is a named mismatch rather than a fabricated value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostFacts {
    /// `hw.model` on macOS.
    pub model: Option<String>,
    /// The CPU brand string.
    pub cpu: Option<String>,
    /// `std::env::consts::OS`.
    pub os: String,
    /// The OS product version.
    pub os_version: Option<String>,
    /// `std::env::consts::ARCH`.
    pub arch: String,
    /// Total physical memory in bytes.
    pub memory_bytes: Option<u64>,
    /// Logical CPUs.
    pub cpus: Option<usize>,
    /// `release` or `debug`: the profile of the harness that is running.
    pub build_profile: String,
    /// `ac`, `battery` or `unknown`, from `pmset -g batt`.
    pub power_supply: Option<String>,
}

impl HostFacts {
    /// Probe the live host. A failed probe leaves the field `None`; the verifier
    /// reports that as a mismatch instead of guessing.
    pub fn probe() -> HostFacts {
        HostFacts {
            model: sysctl("hw.model"),
            cpu: sysctl("machdep.cpu.brand_string"),
            os: std::env::consts::OS.to_owned(),
            os_version: macos_version(),
            arch: std::env::consts::ARCH.to_owned(),
            memory_bytes: crate::performance::physical_memory_bytes()
                .or_else(|| sysctl("hw.memsize").and_then(|value| value.parse().ok())),
            cpus: std::thread::available_parallelism()
                .ok()
                .map(|cpus| cpus.get())
                .or_else(|| sysctl("hw.logicalcpu").and_then(|value| value.parse().ok())),
            build_profile: build_profile().to_owned(),
            power_supply: power_supply(),
        }
    }
}

/// The build profile of the running harness.
pub const fn build_profile() -> &'static str {
    if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    }
}

/// What the measured binary itself says about its build.
///
/// The harness's own profile is not the server's profile: a release harness can
/// launch a debug `hapx`, and that is exactly the mix-up a reference run must
/// refuse. The binary's `--version` line names its profile
/// (`hapx 0.0.1 (release)`), which is the binary's own compile-time statement,
/// not a path guess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeasuredBinary {
    /// The first line of `<binary> --version`, when the probe succeeded.
    pub version_line: Option<String>,
    /// `release` or `debug` as the line reports it, when it names one.
    pub profile: Option<String>,
}

impl MeasuredBinary {
    /// Run `<binary> --version` and parse the profile it reports.
    pub fn probe(path: &Path) -> MeasuredBinary {
        let version_line = command_stdout(&path.display().to_string(), &["--version"]);
        let profile = version_line.as_deref().and_then(profile_from_version_line);
        MeasuredBinary {
            version_line,
            profile,
        }
    }
}

/// Parse `hapx 0.0.1 (release)` (or `(debug)`) into the profile token.
pub fn profile_from_version_line(line: &str) -> Option<String> {
    let start = line.rfind('(')?;
    let end = line[start..].find(')')? + start;
    let token = line[start + 1..end].trim();
    matches!(token, "release" | "debug").then(|| token.to_owned())
}

/// The profile that was checked against the host, reduced to what the report
/// header records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedProfile {
    /// The profile's identifier.
    pub id: String,
    /// The reviewing account.
    pub declared_by: String,
    /// The review date.
    pub declared_at: String,
    /// `model / cpu`, as the report records it.
    pub machine: String,
    /// The build profile that was checked.
    pub build_profile: String,
    /// The measured binary's own `--version` line.
    pub binary_version: String,
    /// The measured binary's build profile, from that line.
    pub binary_profile: String,
    /// The declared CPU concurrency policy (not probeable).
    pub cpu_concurrency: String,
    /// The power/thermal declaration.
    pub power: String,
    /// The editor applicability, including the owning issues.
    pub editor: String,
    /// Things a human should see even though they do not invalidate the run.
    pub warnings: Vec<String>,
}

impl MachineProfile {
    /// Parse a profile document.
    pub fn from_toml(text: &str) -> Result<MachineProfile, toml::de::Error> {
        toml::from_str(text)
    }

    /// Render a profile document (the recorder's output).
    pub fn to_toml(&self) -> Result<String, toml::ser::Error> {
        toml::to_string_pretty(self)
    }

    /// Load a profile from disk, naming the path in every error.
    pub fn load(path: &Path) -> Result<MachineProfile, String> {
        let text = std::fs::read_to_string(path).map_err(|error| {
            format!(
                "the reference profile {} is unreadable: {error}",
                path.display()
            )
        })?;
        MachineProfile::from_toml(&text).map_err(|error| {
            format!(
                "the reference profile {} is invalid: {error}",
                path.display()
            )
        })
    }

    /// Check the declaration against the live host and the harness's enforced
    /// measurement mode. Every mismatch is named; an empty result means the run
    /// may call itself a reference run.
    pub fn verify(
        &self,
        host: &HostFacts,
        measured: &MeasuredBinary,
        cache_index_mode: &str,
        sdk_config_mode: &str,
    ) -> Result<VerifiedProfile, Vec<String>> {
        let mut problems = Vec::new();
        let mut warnings = Vec::new();

        if self.schema != PROFILE_SCHEMA {
            problems.push(format!(
                "schema: profile declares {:?}, expected {PROFILE_SCHEMA:?}",
                self.schema
            ));
        }
        if self.version != PROFILE_VERSION {
            problems.push(format!(
                "version: profile declares {}, expected {PROFILE_VERSION}",
                self.version
            ));
        }
        if self.id.trim().is_empty() || self.id.chars().any(char::is_whitespace) {
            problems.push(format!(
                "id: {0:?} must be non-empty and contain no whitespace",
                self.id
            ));
        }
        if self.declared_by.trim().is_empty()
            || self.declared_by.contains(UNREVIEWED_MARKER)
            || self.declared_by.trim() == "unknown"
        {
            problems.push(format!(
                "declared_by: {:?} is not a reviewed declaration; a recorded profile must be \
                 reviewed and committed by a person",
                self.declared_by
            ));
        }
        if !is_iso_date(self.declared_at.trim()) {
            problems.push(format!(
                "declared_at: {:?} is not a declaration date in YYYY-MM-DD form",
                self.declared_at
            ));
        }
        non_empty(&mut problems, "machine.model", &self.machine.model);
        non_empty(&mut problems, "machine.cpu", &self.machine.cpu);
        non_empty(&mut problems, "machine.os", &self.machine.os);
        non_empty(
            &mut problems,
            "machine.os_version",
            &self.machine.os_version,
        );
        non_empty(&mut problems, "machine.arch", &self.machine.arch);
        non_empty(
            &mut problems,
            "machine.cpu_concurrency",
            &self.machine.cpu_concurrency,
        );

        check(
            &mut problems,
            "machine.model",
            &self.machine.model,
            host.model.as_ref(),
        );
        check(
            &mut problems,
            "machine.cpu",
            &self.machine.cpu,
            host.cpu.as_ref(),
        );
        check(
            &mut problems,
            "machine.os",
            &self.machine.os,
            Some(&host.os),
        );
        check(
            &mut problems,
            "machine.os_version",
            &self.machine.os_version,
            host.os_version.as_ref(),
        );
        check(
            &mut problems,
            "machine.arch",
            &self.machine.arch,
            Some(&host.arch),
        );
        check(
            &mut problems,
            "machine.memory_bytes",
            &self.machine.memory_bytes,
            host.memory_bytes.as_ref(),
        );
        check(
            &mut problems,
            "machine.cpus",
            &self.machine.cpus,
            host.cpus.as_ref(),
        );

        non_empty(&mut problems, "power.supply", &self.power.supply);
        non_empty(&mut problems, "power.notes", &self.power.notes);
        check(
            &mut problems,
            "power.supply",
            &self.power.supply,
            host.power_supply.as_ref(),
        );
        if self.power.supply == "battery" {
            warnings.push(
                "the profile declares battery power; wall-clock numbers from a battery run are \
                 not a stable reference"
                    .to_owned(),
            );
        }

        non_empty(&mut problems, "build.profile", &self.build.profile);
        non_empty(
            &mut problems,
            "build.harness_sha_at_declaration",
            &self.build.harness_sha_at_declaration,
        );
        non_empty(&mut problems, "build.notes", &self.build.notes);
        if !matches!(self.build.profile.as_str(), "release" | "debug") {
            problems.push(format!(
                "build.profile: {:?} is neither `release` nor `debug`",
                self.build.profile
            ));
        }
        check(
            &mut problems,
            "build.profile",
            &self.build.profile,
            Some(&host.build_profile),
        );
        if !is_sha(&self.build.harness_sha_at_declaration) {
            problems.push(format!(
                "build.harness_sha_at_declaration: {:?} is not a commit SHA",
                self.build.harness_sha_at_declaration
            ));
        } else if let Some(head) = crate::performance::harness_commit()
            && !head.starts_with(self.build.harness_sha_at_declaration.trim())
            && !self
                .build
                .harness_sha_at_declaration
                .trim()
                .starts_with(&head)
        {
            warnings.push(format!(
                "the profile was declared against harness {}, this run is {head}; the report's \
                 release_sha/build_identity name the code that produced the numbers",
                self.build.harness_sha_at_declaration
            ));
        }
        // The harness's profile and the measured server's profile are separate
        // facts: a release harness can launch a debug `hapx`. The binary states
        // its own profile in `--version`, and a missing statement is a refusal,
        // not an assumption.
        match measured.profile.as_deref() {
            Some(profile) if profile == self.build.profile => {}
            Some(profile) => problems.push(format!(
                "binary.profile: the measured binary reports {profile}, the profile requires {}",
                self.build.profile
            )),
            None => problems.push(format!(
                "binary.profile: the measured binary did not report its build profile; expected \
                 `(release)` or `(debug)` in `--version`, got {:?}",
                measured.version_line
            )),
        }

        non_empty(&mut problems, "editor.notes", &self.editor.notes);
        match self.editor.applicability.as_str() {
            "not_applicable" => {
                for issue in [90u32, 25] {
                    if !self.editor.owner_issues.contains(&issue) {
                        problems.push(format!(
                            "editor.owner_issues: `not_applicable` must name #{issue} as an owner \
                             of the UI clock"
                        ));
                    }
                }
                if self.editor.name.is_some()
                    || self.editor.version.is_some()
                    || self.editor.extension.is_some()
                {
                    problems.push(
                        "editor: `not_applicable` must not also declare an editor/extension \
                         identity"
                            .to_owned(),
                    );
                }
            }
            "declared" => problems.push(
                "editor: this harness speaks JSON-RPC directly and cannot verify an attached \
                 editor/extension; the editor end-to-end clock is /'s acceptance, so a \
                 `declared` editor cannot be part of a verified reference run"
                    .to_owned(),
            ),
            other => problems.push(format!(
                "editor.applicability: {other:?} is neither `not_applicable` nor `declared`"
            )),
        }

        non_empty(
            &mut problems,
            "measurement.cache_index_mode",
            &self.measurement.cache_index_mode,
        );
        non_empty(
            &mut problems,
            "measurement.sdk_config_mode",
            &self.measurement.sdk_config_mode,
        );
        let declared_cache_mode = self.measurement.cache_index_mode.clone();
        let declared_sdk_mode = self.measurement.sdk_config_mode.clone();
        let live_cache_mode = cache_index_mode.to_owned();
        let live_sdk_mode = sdk_config_mode.to_owned();
        check(
            &mut problems,
            "measurement.cache_index_mode",
            &declared_cache_mode,
            Some(&live_cache_mode),
        );
        check(
            &mut problems,
            "measurement.sdk_config_mode",
            &declared_sdk_mode,
            Some(&live_sdk_mode),
        );

        if !problems.is_empty() {
            return Err(problems);
        }
        Ok(VerifiedProfile {
            id: self.id.clone(),
            declared_by: self.declared_by.clone(),
            declared_at: self.declared_at.clone(),
            machine: format!("{} / {}", self.machine.model, self.machine.cpu),
            build_profile: self.build.profile.clone(),
            binary_version: measured
                .version_line
                .clone()
                .unwrap_or_else(|| "unavailable".to_owned()),
            binary_profile: measured
                .profile
                .clone()
                .unwrap_or_else(|| "unreported".to_owned()),
            cpu_concurrency: self.machine.cpu_concurrency.clone(),
            power: format!("supply {}; {}", self.power.supply, self.power.notes),
            editor: format!("not applicable — / ({})", self.editor.notes.trim()),
            warnings,
        })
    }

    /// The declaration a recorder writes. It is deliberately unreviewed:
    /// [`verify`](Self::verify) refuses it until a person fills in the review
    /// fields and commits it.
    pub fn recorded(host: &HostFacts) -> MachineProfile {
        let model = host.model.clone().unwrap_or_else(|| "unknown".to_owned());
        let cpus = host.cpus.unwrap_or(0);
        let gigs = host.memory_bytes.unwrap_or(0) / (1024 * 1024 * 1024);
        let os_version = host
            .os_version
            .clone()
            .unwrap_or_else(|| "unknown".to_owned());
        let declared_at =
            command_stdout("date", &["+%Y-%m-%d"]).unwrap_or_else(|| "UNRECORDED".to_owned());
        MachineProfile {
            schema: PROFILE_SCHEMA.to_owned(),
            version: PROFILE_VERSION,
            id: format!(
                "{}-{}c-{}g-{}-{}",
                slug(&model),
                cpus,
                gigs,
                slug(&host.os),
                slug(&os_version)
            ),
            declared_at,
            declared_by: format!("{UNREVIEWED_MARKER} — replace with the reviewing account"),
            machine: Machine {
                model,
                cpu: host.cpu.clone().unwrap_or_else(|| "unknown".to_owned()),
                os: host.os.clone(),
                os_version,
                arch: host.arch.clone(),
                memory_bytes: host.memory_bytes.unwrap_or(0),
                cpus,
                cpu_concurrency: format!(
                    "all {cpus} logical CPUs; no cgroup, affinity mask or CPU limit applied"
                ),
            },
            power: Power {
                supply: host
                    .power_supply
                    .clone()
                    .unwrap_or_else(|| "unknown".to_owned()),
                notes: "recorded from the live host; add the thermal observation and confirm the \
                        power supply before review"
                    .to_owned(),
            },
            build: Build {
                profile: host.build_profile.clone(),
                harness_sha_at_declaration: crate::performance::harness_commit()
                    .unwrap_or_else(|| "unknown".to_owned()),
                notes: "the harness and the measured binary must be built with this profile"
                    .to_owned(),
            },
            editor: Editor {
                applicability: "not_applicable".to_owned(),
                name: None,
                version: None,
                extension: None,
                owner_issues: vec![90, 25],
                notes: "the protocol harness drives JSON-RPC directly; real editor \
                        trigger/debounce/presentation timing is /"
                    .to_owned(),
            },
            measurement: Measurement {
                cache_index_mode: CACHE_INDEX_MODE.to_owned(),
                sdk_config_mode: SDK_CONFIG_MODE.to_owned(),
            },
        }
    }
}

fn non_empty(problems: &mut Vec<String>, field: &str, value: &str) {
    if value.trim().is_empty() {
        problems.push(format!("{field}: must not be empty"));
    }
}

fn check<T: PartialEq + std::fmt::Display>(
    problems: &mut Vec<String>,
    field: &str,
    declared: &T,
    live: Option<&T>,
) {
    match live {
        Some(live) if live == declared => {}
        Some(live) => problems.push(format!(
            "{field}: profile declares {declared}, the live host reports {live}"
        )),
        None => problems.push(format!(
            "{field}: profile declares {declared}, but the live host did not report it"
        )),
    }
}

fn is_sha(value: &str) -> bool {
    let value = value.trim();
    value.len() >= 7 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// `YYYY-MM-DD` naming a real calendar day. A declaration date is review
/// metadata, so an impossible date (`2026-02-31`) is a typo to refuse, not a
/// string to accept because its shape looks right.
fn is_iso_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    let digits = |range: std::ops::Range<usize>| -> Option<u32> {
        let slice = value.get(range)?;
        if !slice.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        slice.parse().ok()
    };
    let (Some(year), Some(month), Some(day)) = (digits(0..4), digits(5..7), digits(8..10)) else {
        return false;
    };
    if year < 2000 {
        return false;
    }
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => return false,
    };
    (1..=days_in_month).contains(&day)
}

/// The Gregorian leap-year rule (the declaration date is not near a calendar
/// reform, so the proleptic rule is enough).
fn is_leap_year(year: u32) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

fn slug(value: &str) -> String {
    let mut slug = String::new();
    for character in value.chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.trim_matches('-').to_owned()
}

fn command_stdout(command: &str, arguments: &[&str]) -> Option<String> {
    let output = std::process::Command::new(command)
        .args(arguments)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn sysctl(key: &str) -> Option<String> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    command_stdout("sysctl", &["-n", key])
}

fn macos_version() -> Option<String> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    command_stdout("sw_vers", &["-productVersion"])
}

fn power_supply() -> Option<String> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let output = command_stdout("pmset", &["-g", "batt"])?;
    let first = output.lines().next().unwrap_or_default();
    if first.contains("AC Power") {
        Some("ac".to_owned())
    } else if first.contains("Battery Power") {
        Some("battery".to_owned())
    } else {
        Some("unknown".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host() -> HostFacts {
        HostFacts {
            model: Some("ExampleModel".to_owned()),
            cpu: Some("Example CPU".to_owned()),
            os: "macos".to_owned(),
            os_version: Some("27.0.1".to_owned()),
            arch: "aarch64".to_owned(),
            memory_bytes: Some(34_359_738_368),
            cpus: Some(10),
            build_profile: "release".to_owned(),
            power_supply: Some("ac".to_owned()),
        }
    }

    fn measured() -> MeasuredBinary {
        MeasuredBinary {
            version_line: Some("hapx 0.0.1 (release)".to_owned()),
            profile: Some("release".to_owned()),
        }
    }

    fn profile() -> MachineProfile {
        MachineProfile {
            schema: PROFILE_SCHEMA.to_owned(),
            version: PROFILE_VERSION,
            id: "m1max-test".to_owned(),
            declared_at: "2026-11-04".to_owned(),
            declared_by: "ci-reviewer".to_owned(),
            machine: Machine {
                model: "ExampleModel".to_owned(),
                cpu: "Example CPU".to_owned(),
                os: "macos".to_owned(),
                os_version: "27.0.1".to_owned(),
                arch: "aarch64".to_owned(),
                memory_bytes: 34_359_738_368,
                cpus: 10,
                cpu_concurrency: "all 10 logical CPUs".to_owned(),
            },
            power: Power {
                supply: "ac".to_owned(),
                notes: "AC attached; no low-power mode".to_owned(),
            },
            build: Build {
                profile: "release".to_owned(),
                harness_sha_at_declaration: "02e5d961".to_owned(),
                notes: "release harness and release hapx".to_owned(),
            },
            editor: Editor {
                applicability: "not_applicable".to_owned(),
                name: None,
                version: None,
                extension: None,
                owner_issues: vec![90, 25],
                notes: "protocol harness".to_owned(),
            },
            measurement: Measurement {
                cache_index_mode: CACHE_INDEX_MODE.to_owned(),
                sdk_config_mode: SDK_CONFIG_MODE.to_owned(),
            },
        }
    }

    #[test]
    fn a_matching_profile_verifies() {
        let verified = profile()
            .verify(&host(), &measured(), CACHE_INDEX_MODE, SDK_CONFIG_MODE)
            .expect("the synthetic profile matches the synthetic host");
        assert_eq!(verified.machine, "ExampleModel / Example CPU");
        assert_eq!(verified.build_profile, "release");
        assert!(verified.editor.contains("/"), "{}", verified.editor);
    }

    #[test]
    fn every_machine_mismatch_is_named() {
        let mut host = host();
        host.model = Some("MacStudio1,1".to_owned());
        host.cpu = Some("Apple M3 Ultra".to_owned());
        host.os_version = Some("26.4".to_owned());
        host.arch = "x86_64".to_owned();
        host.memory_bytes = Some(64 * 1024 * 1024 * 1024);
        host.cpus = Some(20);
        host.power_supply = Some("battery".to_owned());
        host.build_profile = "debug".to_owned();
        let problems = profile()
            .verify(&host, &measured(), CACHE_INDEX_MODE, SDK_CONFIG_MODE)
            .expect_err("a different host must be refused");
        for field in [
            "machine.model",
            "machine.cpu",
            "machine.os_version",
            "machine.arch",
            "machine.memory_bytes",
            "machine.cpus",
            "power.supply",
            "build.profile",
        ] {
            assert!(
                problems.iter().any(|problem| problem.starts_with(field)),
                "{field} is not named in {problems:?}"
            );
        }
    }

    #[test]
    fn a_missing_live_fact_is_a_mismatch_not_a_pass() {
        let mut host = host();
        host.model = None;
        host.memory_bytes = None;
        host.cpus = None;
        host.power_supply = None;
        let problems = profile()
            .verify(&host, &measured(), CACHE_INDEX_MODE, SDK_CONFIG_MODE)
            .expect_err("an unprobeable host cannot be the reference machine");
        for field in [
            "machine.model",
            "machine.memory_bytes",
            "machine.cpus",
            "power.supply",
        ] {
            assert!(
                problems
                    .iter()
                    .any(|problem| problem.starts_with(field) && problem.contains("did not report")),
                "{field} is not named in {problems:?}"
            );
        }
    }

    #[test]
    fn a_mode_mismatch_is_refused() {
        let problems = profile()
            .verify(
                &host(),
                &measured(),
                "some other cache mode",
                SDK_CONFIG_MODE,
            )
            .expect_err("a different cache mode is a different measurement");
        assert!(
            problems
                .iter()
                .any(|problem| problem.starts_with("measurement.cache_index_mode")),
            "{problems:?}"
        );
        let problems = profile()
            .verify(&host(), &measured(), CACHE_INDEX_MODE, "another SDK mode")
            .expect_err("a different SDK mode is a different measurement");
        assert!(
            problems
                .iter()
                .any(|problem| problem.starts_with("measurement.sdk_config_mode")),
            "{problems:?}"
        );
    }

    #[test]
    fn an_unreviewed_or_declared_editor_profile_is_refused() {
        let mut unreviewed = profile();
        unreviewed.declared_by =
            format!("{UNREVIEWED_MARKER} — replace with the reviewing account");
        let problems = unreviewed
            .verify(&host(), &measured(), CACHE_INDEX_MODE, SDK_CONFIG_MODE)
            .expect_err("a recorded profile must be reviewed");
        assert!(
            problems
                .iter()
                .any(|problem| problem.starts_with("declared_by")),
            "{problems:?}"
        );

        let mut declared = profile();
        declared.editor.applicability = "declared".to_owned();
        declared.editor.name = Some("Zed".to_owned());
        declared.editor.version = Some("0.200".to_owned());
        declared.editor.extension = Some("arkts".to_owned());
        let problems = declared
            .verify(&host(), &measured(), CACHE_INDEX_MODE, SDK_CONFIG_MODE)
            .expect_err("the harness cannot verify an attached editor");
        assert!(
            problems
                .iter()
                .any(|problem| problem.starts_with("editor:")),
            "{problems:?}"
        );

        let mut missing_owner = profile();
        missing_owner.editor.owner_issues = vec![25];
        let problems = missing_owner
            .verify(&host(), &measured(), CACHE_INDEX_MODE, SDK_CONFIG_MODE)
            .expect_err("the UI owner issues must be named");
        assert!(
            problems
                .iter()
                .any(|problem| problem.starts_with("editor.owner_issues")),
            "{problems:?}"
        );
    }

    #[test]
    fn the_record_escape_hatch_round_trips_and_requires_review() {
        let recorded = MachineProfile::recorded(&host());
        assert!(recorded.declared_by.contains(UNREVIEWED_MARKER));
        let text = recorded.to_toml().expect("serialize a recorded profile");
        let parsed = MachineProfile::from_toml(&text).expect("parse the recorded profile");
        assert_eq!(parsed, recorded);
        assert!(
            parsed
                .verify(&host(), &measured(), CACHE_INDEX_MODE, SDK_CONFIG_MODE)
                .is_err(),
            "the recorder's output must be refused until it is reviewed"
        );

        let mut reviewed = parsed;
        reviewed.declared_by = "ci-reviewer".to_owned();
        reviewed.declared_at = "2026-11-04".to_owned();
        reviewed.power.notes =
            "AC attached; no low-power mode; thermal pressure not observed".to_owned();
        assert!(
            reviewed
                .verify(&host(), &measured(), CACHE_INDEX_MODE, SDK_CONFIG_MODE)
                .is_ok(),
            "a reviewed recording of the same host is the documented escape hatch"
        );
    }

    #[test]
    fn a_missing_profile_file_is_named() {
        let error = MachineProfile::load(Path::new("/nonexistent/hapx-reference-machine.toml"))
            .expect_err("a missing profile cannot verify");
        assert!(
            error.contains("/nonexistent/hapx-reference-machine.toml"),
            "{error}"
        );
    }

    #[test]
    fn the_version_line_names_the_build_profile() {
        assert_eq!(
            profile_from_version_line("hapx 0.0.1 (release)").as_deref(),
            Some("release")
        );
        assert_eq!(
            profile_from_version_line("hapx 0.0.1 (debug)\n").as_deref(),
            Some("debug")
        );
        assert_eq!(profile_from_version_line("hapx 0.0.1"), None);
        assert_eq!(profile_from_version_line("hapx 0.0.1 (custom)"), None);
        let verified = profile()
            .verify(
                &host(),
                &MeasuredBinary {
                    version_line: Some("hapx 0.0.1 (release)".to_owned()),
                    profile: Some("release".to_owned()),
                },
                CACHE_INDEX_MODE,
                SDK_CONFIG_MODE,
            )
            .expect("matching binary profile verifies");
        assert_eq!(verified.binary_profile, "release");
        assert_eq!(verified.binary_version, "hapx 0.0.1 (release)");
        assert_eq!(verified.cpu_concurrency, "all 10 logical CPUs");
    }

    /// The defect the first review reproduced: a release harness pointed at a
    /// debug server must be refused, because the harness profile is not the
    /// measured binary's profile.
    #[test]
    fn a_debug_measured_binary_is_refused() {
        let measured = MeasuredBinary {
            version_line: Some("hapx 0.0.1 (debug)".to_owned()),
            profile: Some("debug".to_owned()),
        };
        let problems = profile()
            .verify(&host(), &measured, CACHE_INDEX_MODE, SDK_CONFIG_MODE)
            .expect_err("a release profile cannot be measured with a debug server");
        assert!(
            problems
                .iter()
                .any(|problem| problem.starts_with("binary.profile")
                    && problem.contains("reports debug")
                    && problem.contains("requires release")),
            "{problems:?}"
        );
    }

    #[test]
    fn a_binary_that_does_not_report_its_profile_is_refused() {
        let measured = MeasuredBinary {
            version_line: Some("hapx 0.0.1".to_owned()),
            profile: None,
        };
        let problems = profile()
            .verify(&host(), &measured, CACHE_INDEX_MODE, SDK_CONFIG_MODE)
            .expect_err("an unstated binary profile is missing evidence");
        assert!(
            problems
                .iter()
                .any(|problem| problem.starts_with("binary.profile")),
            "{problems:?}"
        );
    }

    #[test]
    fn the_declaration_date_must_be_a_date() {
        for valid in ["2026-11-04", "2000-01-01", "2099-12-31"] {
            assert!(is_iso_date(valid), "{valid}");
        }
        for invalid in [
            "2026-13-04",
            "2026-11-32",
            "2026-02-29",
            "2026-02-31",
            "2026-04-31",
            "2026-06-31",
            "2026-1-4",
            "26-11-04",
            "2026/11/04",
            "",
        ] {
            assert!(!is_iso_date(invalid), "{invalid}");
        }
        assert!(is_iso_date("2024-02-29"), "2024 is a leap year");
        assert!(is_iso_date("2000-02-29"), "2000 is a leap year");
        assert!(!is_iso_date("1900-02-29"), "1900 is not a leap year");
        let mut profile = profile();
        profile.declared_at = "2026-13-40".to_owned();
        let problems = profile
            .verify(&host(), &measured(), CACHE_INDEX_MODE, SDK_CONFIG_MODE)
            .expect_err("an impossible declaration date is refused");
        assert!(
            problems
                .iter()
                .any(|problem| problem.starts_with("declared_at")),
            "{problems:?}"
        );
    }
}
