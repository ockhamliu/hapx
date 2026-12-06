//! The opt-in DevEco oracle: explicit path, temporary copies, build-checked.
//!
//! There is no auto-discovery. The only entry point is an explicit
//! `HAPX_DEVECO_FORMAT_SH` value naming the installed
//! `<DevEco>.app/Contents/bin/format.sh`; an unset or empty variable means the
//! caller skips the opt-in test with a printed line, while a set-but-invalid
//! path is an error. The oracle never writes to the installation: every input
//! is copied below a temporary directory, the formatter runs on that copy, and
//! the directory is removed on success, failure, non-zero exit and timeout.
//!
//! A run is pinned to one IDE build and one `format.sh` digest. The updater
//! refuses to mutate a corpus whose `oracle.tsv` records a different build or
//! a different script hash, because silently mixing builds is exactly the
//! drift this corpus exists to prevent. Version changes belong in a new
//! `fixtures/deveco/<version>/` directory.

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::corpus::{Case, Classification, Corpus};
use crate::sha256_hex;

/// The environment variable naming the DevEco formatter script.
pub const ENV_VAR: &str = "HAPX_DEVECO_FORMAT_SH";
/// The environment variable that turns the differ into the updater.
pub const UPDATE_ENV_VAR: &str = "HAPX_DEVECO_UPDATE";
/// The only invocation argument this harness records and runs.
pub const DEFAULT_ARGS: &str = "-allowDefaults";
/// The default per-file timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// The installation identity recorded in `oracle.tsv` and every manifest row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OracleIdentity {
    /// `product-info.json` `name`, e.g. `DevEco Studio`.
    pub product_name: String,
    /// `product-info.json` `version`, e.g. `26.0.0.851`.
    pub product_version: String,
    /// `product-info.json` `buildNumber`, e.g. `261.23567.138.36.2600851`.
    pub build_number: String,
    /// The `DS-` build identity, e.g. `DS-261.23567.138.36.2600851`.
    pub build_identity: String,
    /// The canonical `format.sh` path used for the recorded run.
    pub format_sh: PathBuf,
    /// SHA-256 of `format.sh` at record time.
    pub format_sh_sha256: String,
    /// The invocation arguments, exactly `-allowDefaults` today.
    pub args: String,
}

impl OracleIdentity {
    /// Read and validate a committed `oracle.tsv`.
    ///
    /// This does not require the recorded external path to exist: the file is
    /// provenance, and the hermetic corpus test must run without DevEco. The
    /// opt-in [`Oracle::from_format_sh`] is what checks a live installation.
    pub fn from_file(path: &Path) -> Result<OracleIdentity, String> {
        let text = fs::read_to_string(path)
            .map_err(|error| format!("read oracle provenance {}: {error}", path.display()))?;
        let mut lines = text.lines();
        let header = lines
            .next()
            .ok_or_else(|| format!("{} is empty", path.display()))?;
        if header != "key\tvalue" {
            return Err(format!(
                "{} header must be \"key<TAB>value\", found {header:?}",
                path.display()
            ));
        }
        let mut values = std::collections::BTreeMap::new();
        for (index, line) in lines.enumerate() {
            let (key, value) = line.split_once('\t').ok_or_else(|| {
                format!(
                    "{} line {} is not a two-column key/value row",
                    path.display(),
                    index + 2
                )
            })?;
            if values.insert(key.to_owned(), value.to_owned()).is_some() {
                return Err(format!("{} repeats the {key:?} key", path.display()));
            }
        }
        let known = [
            "product_name",
            "product_version",
            "build_number",
            "build_identity",
            "format_sh",
            "format_sh_sha256",
            "args",
        ];
        for key in values.keys() {
            if !known.contains(&key.as_str()) {
                return Err(format!(
                    "{} contains unknown key {key:?}; expected {known:?}",
                    path.display()
                ));
            }
        }
        let required = |key: &str| -> Result<String, String> {
            values
                .get(key)
                .cloned()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("{} is missing {key:?}", path.display()))
        };
        let product_name = required("product_name")?;
        if !product_name.contains("DevEco Studio") {
            return Err(format!(
                "{} product_name {product_name:?} is not DevEco Studio",
                path.display()
            ));
        }
        let product_version = required("product_version")?;
        let build_number = required("build_number")?;
        let build_identity = required("build_identity")?;
        let expected_identity = format!("DS-{build_number}");
        if build_identity != expected_identity {
            return Err(format!(
                "{} build_identity {build_identity:?} does not match build_number {build_number:?}",
                path.display()
            ));
        }
        let format_sh = PathBuf::from(required("format_sh")?);
        let format_sh_sha256 = required("format_sh_sha256")?;
        if !is_sha256(&format_sh_sha256) {
            return Err(format!(
                "{} format_sh_sha256 is not a lowercase SHA-256",
                path.display()
            ));
        }
        let args = required("args")?;
        if args != DEFAULT_ARGS {
            return Err(format!(
                "{} records args {args:?}; this harness supports only {DEFAULT_ARGS:?}",
                path.display()
            ));
        }
        Ok(OracleIdentity {
            product_name,
            product_version,
            build_number,
            build_identity,
            format_sh,
            format_sh_sha256,
            args,
        })
    }

    /// The per-row build spelling, e.g. `26.0.0.851 (DS-...)`.
    pub fn manifest_build(&self) -> String {
        format!("{} ({})", self.product_version, self.build_identity)
    }

    /// The `format.sh` digest as recorded.
    pub fn format_sh_sha256(&self) -> &str {
        &self.format_sh_sha256
    }

    /// The canonical `oracle.tsv` body for this identity.
    pub fn render(&self) -> String {
        format!(
            "key\tvalue\nproduct_name\t{}\nproduct_version\t{}\nbuild_number\t{}\n\
             build_identity\t{}\nformat_sh\t{}\nformat_sh_sha256\t{}\nargs\t{}\n",
            self.product_name,
            self.product_version,
            self.build_number,
            self.build_identity,
            self.format_sh.display(),
            self.format_sh_sha256,
            self.args
        )
    }

    /// Record this identity as `<root>/oracle.tsv`, atomically and only when
    /// the bytes differ. The updater calls this after rewriting a corpus so
    /// the build and `format.sh` digest are always part of the committed
    /// evidence.
    pub fn write_provenance(&self, root: &Path) -> Result<(), String> {
        let path = root.join(crate::corpus::ORACLE_FILE);
        let text = self.render();
        if fs::read_to_string(&path).ok().as_deref() == Some(text.as_str()) {
            return Ok(());
        }
        write_atomic(&path, text.as_bytes())
    }
}

/// Differ versus updater.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncMode {
    /// Report drift, write nothing.
    Diff,
    /// Replace committed oracle files (and exact expected files) and rewrite
    /// the manifest digests.
    Update,
}

impl SyncMode {
    /// Read [`UPDATE_ENV_VAR`]. Unset, empty, `0`, `false` and `no` mean
    /// [`SyncMode::Diff`]; `1`, `true` and `yes` mean [`SyncMode::Update`];
    /// anything else is an error, never a guess.
    pub fn from_env() -> Result<SyncMode, String> {
        match std::env::var(UPDATE_ENV_VAR) {
            Ok(value) => SyncMode::parse(&value),
            Err(std::env::VarError::NotPresent) => Ok(SyncMode::Diff),
            Err(error) => Err(format!("{UPDATE_ENV_VAR}: {error}")),
        }
    }

    /// Parse an explicit value (used by [`from_env`](Self::from_env) and tests).
    pub fn parse(value: &str) -> Result<SyncMode, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "0" | "false" | "no" => Ok(SyncMode::Diff),
            "1" | "true" | "yes" => Ok(SyncMode::Update),
            other => Err(format!(
                "{UPDATE_ENV_VAR}={other:?} is not one of 0, 1, false, true, no or yes"
            )),
        }
    }
}

/// Why a committed oracle changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriftKind {
    /// The expected target is unchanged (safety, version or unsupported).
    OracleOnly,
    /// The case is exact, so the expected target follows the oracle.
    OracleAndExpected,
}

/// One case whose fresh oracle output differs from the committed bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncDrift {
    /// Case id.
    pub id: String,
    /// Whether the expected file also needs to change.
    pub kind: DriftKind,
    /// Committed oracle byte length.
    pub previous_bytes: usize,
    /// Fresh oracle byte length.
    pub current_bytes: usize,
}

/// The result of one differ/updater pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncReport {
    /// The live identity that was checked.
    pub identity: OracleIdentity,
    /// Cases run.
    pub checked: usize,
    /// Cases with changed oracle output.
    pub drift: Vec<SyncDrift>,
    /// Whether files were written (always false in [`SyncMode::Diff`]).
    pub updated: bool,
}

impl SyncReport {
    /// Whether the committed corpus matches the live oracle.
    pub fn is_clean(&self) -> bool {
        self.drift.is_empty()
    }

    /// A greppable multi-line report.
    pub fn render(&self) -> String {
        let mut text = format!(
            "oracle {} ({}): {} cases checked, {} drift, updated={}\n",
            self.identity.product_version,
            self.identity.build_identity,
            self.checked,
            self.drift.len(),
            self.updated
        );
        for drift in &self.drift {
            let expected = match drift.kind {
                DriftKind::OracleOnly => "expected unchanged",
                DriftKind::OracleAndExpected => "expected updated from oracle",
            };
            text.push_str(&format!(
                "  drift {}: oracle {} -> {} bytes; {expected}\n",
                drift.id, drift.previous_bytes, drift.current_bytes
            ));
        }
        text
    }
}

/// A validated live DevEco formatter.
#[derive(Debug, Clone)]
pub struct Oracle {
    identity: OracleIdentity,
    timeout: Duration,
    temp_root: PathBuf,
}

impl Oracle {
    /// Resolve [`ENV_VAR`]. `Ok(None)` means the variable is unset or empty and
    /// the caller should print its skip line; a set-but-invalid value is
    /// [`Err`], never a fallback.
    pub fn from_env() -> Result<Option<Oracle>, String> {
        Oracle::from_env_value(std::env::var_os(ENV_VAR))
    }

    /// [`from_env`](Self::from_env) with the value supplied explicitly, so the
    /// skip/error contract is testable without mutating the process
    /// environment.
    pub fn from_env_value(value: Option<OsString>) -> Result<Option<Oracle>, String> {
        match value {
            None => Ok(None),
            Some(value) if value.is_empty() => Ok(None),
            Some(value) => {
                let path = PathBuf::from(value);
                Oracle::from_format_sh(&path).map(Some)
            }
        }
    }

    /// Validate an explicitly named `<DevEco>.app/Contents/bin/format.sh`.
    ///
    /// The file must be an executable named `format.sh` below
    /// `Contents/bin`, and the adjacent `Contents/Resources/product-info.json`
    /// must identify a DevEco Studio installation. No installation is
    /// discovered or modified.
    pub fn from_format_sh(path: &Path) -> Result<Oracle, String> {
        let identity = read_identity(path)?;
        Ok(Oracle {
            identity,
            timeout: DEFAULT_TIMEOUT,
            temp_root: std::env::temp_dir(),
        })
    }

    /// Override the per-file timeout (tests use a short one).
    pub fn with_timeout(mut self, timeout: Duration) -> Oracle {
        self.timeout = timeout;
        self
    }

    /// Override where temporary copies are created (tests inspect cleanup).
    pub fn with_temp_root(mut self, temp_root: impl Into<PathBuf>) -> Oracle {
        self.temp_root = temp_root.into();
        self
    }

    /// The validated installation identity.
    pub fn identity(&self) -> &OracleIdentity {
        &self.identity
    }

    /// The per-file timeout.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Format one case on a temporary copy and return the resulting bytes.
    ///
    /// The input file is never passed to DevEco; only the copy is. A non-zero
    /// exit, a missing output or a timeout is an error, and the temporary
    /// directory is dropped before the error returns.
    pub fn format_one(&self, case: &Case) -> Result<Vec<u8>, String> {
        let file_name = case
            .input
            .file_name()
            .ok_or_else(|| format!("case {} input has no file name", case.id))?;
        let temp = tempfile::Builder::new()
            .prefix("hapx-deveco-oracle-")
            .tempdir_in(&self.temp_root)
            .map_err(|error| {
                format!(
                    "create temporary directory below {}: {error}",
                    self.temp_root.display()
                )
            })?;
        let target = temp.path().join(file_name);
        fs::copy(&case.input, &target).map_err(|error| {
            format!(
                "copy {} to temporary copy {}: {error}",
                case.input.display(),
                target.display()
            )
        })?;
        let stdout_path = temp.path().join("stdout.log");
        let stderr_path = temp.path().join("stderr.log");
        let stdout = fs::File::create(&stdout_path)
            .map_err(|error| format!("create {}: {error}", stdout_path.display()))?;
        let stderr = fs::File::create(&stderr_path)
            .map_err(|error| format!("create {}: {error}", stderr_path.display()))?;
        let mut child = Command::new(&self.identity.format_sh)
            .args(self.identity.args.split_whitespace())
            .arg(&target)
            .current_dir(temp.path())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .spawn()
            .map_err(|error| {
                format!(
                    "execute {} for case {}: {error}",
                    self.identity.format_sh.display(),
                    case.id
                )
            })?;
        let status = match wait_with_timeout(&mut child, self.timeout) {
            Ok(status) => status,
            Err(reason) => {
                return Err(format!(
                    "oracle failed for case {}: {reason}{}",
                    case.id,
                    log_context(&stdout_path, &stderr_path)
                ));
            }
        };
        if !status.success() {
            return Err(format!(
                "oracle exited with {status} for case {}{}",
                case.id,
                log_context(&stdout_path, &stderr_path)
            ));
        }
        let bytes = fs::read(&target).map_err(|error| {
            format!(
                "read oracle output {} for case {}: {error}",
                target.display(),
                case.id
            )
        })?;
        Ok(bytes)
    }

    /// Run every case, then either report drift or rewrite the committed
    /// oracle files (and exact expected files) plus the manifest digests.
    ///
    /// All oracle runs complete before the first write, so a failure cannot
    /// leave a half-updated corpus. The live identity must match the recorded
    /// provenance exactly.
    pub fn sync(&self, corpus: &mut Corpus, mode: SyncMode) -> Result<SyncReport, String> {
        self.check_provenance(corpus.identity())?;
        let cases = corpus.cases().to_vec();
        let mut plans = Vec::with_capacity(cases.len());
        for (index, case) in cases.iter().enumerate() {
            let current = self.format_one(case)?;
            let previous = fs::read(&case.oracle)
                .map_err(|error| format!("read {}: {error}", case.oracle.display()))?;
            let expected = fs::read(&case.expected)
                .map_err(|error| format!("read {}: {error}", case.expected.display()))?;
            if current == previous {
                continue;
            }
            if matches!(
                case.classification,
                Classification::SafetyDivergence | Classification::VersionDivergence
            ) && current == expected
            {
                return Err(format!(
                    "fresh oracle for {} equals the safety target; the {} classification no \
                     longer holds and must be reviewed instead of auto-accepted",
                    case.id,
                    case.classification.name()
                ));
            }
            plans.push((index, current, previous.len()));
        }
        let drift = plans
            .iter()
            .map(|(index, current, previous_bytes)| {
                let case = &cases[*index];
                SyncDrift {
                    id: case.id.clone(),
                    kind: if case.classification == Classification::Exact {
                        DriftKind::OracleAndExpected
                    } else {
                        DriftKind::OracleOnly
                    },
                    previous_bytes: *previous_bytes,
                    current_bytes: current.len(),
                }
            })
            .collect::<Vec<_>>();
        if mode == SyncMode::Update {
            for (index, current, _) in &plans {
                let case = &cases[*index];
                write_atomic(&case.oracle, current)?;
                let expected = if case.classification == Classification::Exact {
                    write_atomic(&case.expected, current)?;
                    current.clone()
                } else {
                    fs::read(&case.expected)
                        .map_err(|error| format!("read {}: {error}", case.expected.display()))?
                };
                let stored = &mut corpus.cases_mut()[*index];
                stored.oracle_sha256 = sha256_hex(current);
                stored.expected_sha256 = sha256_hex(&expected);
            }
            if !plans.is_empty() {
                corpus.save_manifest()?;
            }
            self.identity.write_provenance(corpus.root())?;
        }
        Ok(SyncReport {
            identity: self.identity.clone(),
            checked: cases.len(),
            drift,
            updated: mode == SyncMode::Update && !plans.is_empty(),
        })
    }

    fn check_provenance(&self, recorded: &OracleIdentity) -> Result<(), String> {
        if self.identity.product_version != recorded.product_version
            || self.identity.build_identity != recorded.build_identity
        {
            return Err(format!(
                "oracle build {} ({}) does not match corpus provenance {} ({}); record a new \
                 fixtures/deveco/<version>/ directory instead of rewriting this one",
                self.identity.product_version,
                self.identity.build_identity,
                recorded.product_version,
                recorded.build_identity
            ));
        }
        if self.identity.format_sh_sha256 != recorded.format_sh_sha256 {
            return Err(format!(
                "{} SHA-256 {} does not match corpus provenance {}; the formatter changed without \
                 a new version directory",
                self.identity.format_sh.display(),
                self.identity.format_sh_sha256,
                recorded.format_sh_sha256
            ));
        }
        Ok(())
    }
}

fn read_identity(format_sh: &Path) -> Result<OracleIdentity, String> {
    let format_sh = fs::canonicalize(format_sh)
        .map_err(|error| format!("resolve format.sh {}: {error}", format_sh.display()))?;
    if format_sh.file_name() != Some(std::ffi::OsStr::new("format.sh")) {
        return Err(format!(
            "{ENV_VAR}={} is not a file named format.sh",
            format_sh.display()
        ));
    }
    let bin = format_sh
        .parent()
        .ok_or_else(|| format!("{} has no parent", format_sh.display()))?;
    if bin.file_name() != Some(std::ffi::OsStr::new("bin")) {
        return Err(format!(
            "{ENV_VAR}={} is not below a Contents/bin directory",
            format_sh.display()
        ));
    }
    let contents = bin
        .parent()
        .ok_or_else(|| format!("{} has no Contents directory", bin.display()))?;
    if contents.file_name() != Some(std::ffi::OsStr::new("Contents")) {
        return Err(format!(
            "{ENV_VAR}={} is not a DevEco Studio Contents/bin/format.sh",
            format_sh.display()
        ));
    }
    let product_info_path = contents.join("Resources/product-info.json");
    let product_info = fs::read_to_string(&product_info_path)
        .map_err(|error| format!("read {}: {error}", product_info_path.display()))?;
    let product_info: Value = serde_json::from_str(&product_info)
        .map_err(|error| format!("parse {}: {error}", product_info_path.display()))?;
    let product_name = product_info
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{} has no string name", product_info_path.display()))?;
    if !product_name.contains("DevEco Studio") {
        return Err(format!(
            "{} names {product_name:?}, not DevEco Studio",
            product_info_path.display()
        ));
    }
    let product_version = product_info
        .get("version")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{} has no version", product_info_path.display()))?;
    let build_number = product_info
        .get("buildNumber")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{} has no buildNumber", product_info_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata = fs::metadata(&format_sh)
            .map_err(|error| format!("stat {}: {error}", format_sh.display()))?;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err(format!("{} is not executable", format_sh.display()));
        }
    }
    let bytes =
        fs::read(&format_sh).map_err(|error| format!("read {}: {error}", format_sh.display()))?;
    Ok(OracleIdentity {
        product_name: product_name.to_owned(),
        product_version: product_version.to_owned(),
        build_number: build_number.to_owned(),
        build_identity: format!("DS-{build_number}"),
        format_sh,
        format_sh_sha256: sha256_hex(&bytes),
        args: DEFAULT_ARGS.to_owned(),
    })
}

fn wait_with_timeout(child: &mut Child, timeout: Duration) -> Result<ExitStatus, String> {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {}
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("wait for formatter: {error}"));
            }
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("timed out after {} ms", timeout.as_millis()));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn log_context(stdout: &Path, stderr: &Path) -> String {
    let mut lines = Vec::new();
    for path in [stdout, stderr] {
        if let Ok(text) = fs::read_to_string(path) {
            let tail = text
                .lines()
                .rev()
                .take(6)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join(" | ");
            if !tail.is_empty() {
                lines.push(format!(
                    "{}: {tail}",
                    path.file_name().unwrap_or_default().to_string_lossy()
                ));
            }
        }
    }
    if lines.is_empty() {
        String::new()
    } else {
        format!(" [{}]", lines.join("; "))
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let temporary = path.with_extension(format!(
        "{}.tmp",
        path.extension()
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or_default()
    ));
    {
        let mut file = fs::File::create(&temporary)
            .map_err(|error| format!("create {}: {error}", temporary.display()))?;
        file.write_all(bytes)
            .map_err(|error| format!("write {}: {error}", temporary.display()))?;
        file.sync_all()
            .map_err(|error| format!("sync {}: {error}", temporary.display()))?;
    }
    fs::rename(&temporary, path).map_err(|error| format!("replace {}: {error}", path.display()))?;
    Ok(())
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}
