// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Identity of the binary under test.
//!
//! A latency or correctness number is meaningless without the bytes that
//! produced it. This module records the path as given, the canonical path, the
//! SHA-256 of the file, its size, the version the binary reports through its
//! own public `--version`, and the debug/release profile it was built with.
//!
//! # Profile inference is explicit about its source
//!
//! `--server-profile` wins. Otherwise the path is inspected for a `debug` or
//! `release` path component (as written by Cargo's `target/{debug,release}`)
//! and the record says `path-inferred`. A path with neither is `unknown`: the
//! run must not present a debug server's latency as a release measurement.

use std::{
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The DevEco/SDK/IDE identity a hapx toolchain resolves.
///
/// The CLI owns toolchain selection; this crate records the plain facts and the
/// reason a resolution failed, so a native-only run still names the IDE that
/// installed the SDK it measures against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdeIdentity {
    /// `resolved` or `unavailable`.
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The IDE/DevEco version the toolchain was registered from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ide_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sdk_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub registry_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<PathBuf>,
    /// Where the facts came from, and what failed when they are missing.
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl IdeIdentity {
    pub fn unavailable(error: impl Into<String>) -> Self {
        Self {
            status: "unavailable".to_owned(),
            name: None,
            kind: None,
            ide_version: None,
            sdk_version: None,
            root: None,
            registry_status: None,
            node: None,
            source: "hapx toolchain registry".to_owned(),
            error: Some(error.into()),
        }
    }
}

/// How long the identity probe waits for `<binary> --version`.
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
/// The longest version line kept; a server that prints a novel is truncated to
/// this many characters, with the truncation named in `versionSource`.
const VERSION_LIMIT: usize = 240;

/// The build profile of the measured binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Profile {
    Debug,
    Release,
}

impl Profile {
    pub fn as_str(self) -> &'static str {
        match self {
            Profile::Debug => "debug",
            Profile::Release => "release",
        }
    }
}

/// The value of `--server-profile`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileArgument {
    Auto,
    Debug,
    Release,
}

/// A file's content identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileIdentity {
    /// The path as given by the caller.
    pub path: PathBuf,
    /// The canonical path, when it could be resolved.
    pub canonical: PathBuf,
    pub sha256: String,
    pub size_bytes: u64,
}

impl FileIdentity {
    pub fn read(path: &Path) -> Result<FileIdentity> {
        let canonical = path
            .canonicalize()
            .with_context(|| format!("cannot canonicalize the measured path {}", path.display()))?;
        let (sha256, size_bytes) = sha256_file(&canonical)?;
        Ok(FileIdentity {
            path: path.to_path_buf(),
            canonical,
            sha256,
            size_bytes,
        })
    }
}

/// The measured server binary and everything known about how it was built.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinaryIdentity {
    #[serde(flatten)]
    pub file: FileIdentity,
    /// The first line of `<binary> --version`, when the probe succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// `cli --version`, or the reason no version was recorded.
    pub version_source: String,
    /// `debug`, `release`, or absent when neither could be established.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<Profile>,
    /// `explicit --server-profile`, `path-inferred`, or `unknown`.
    pub profile_source: String,
}

impl BinaryIdentity {
    /// Inspect `path`, honouring an explicit profile when one was requested.
    pub fn detect(path: &Path, profile: ProfileArgument) -> Result<BinaryIdentity> {
        let file = FileIdentity::read(path)?;
        let (version, version_source) = probe_version(&file.canonical);
        let (profile, profile_source) = match profile {
            ProfileArgument::Debug => (Some(Profile::Debug), "explicit --server-profile"),
            ProfileArgument::Release => (Some(Profile::Release), "explicit --server-profile"),
            ProfileArgument::Auto => match infer_profile(path) {
                Some(profile) => (Some(profile), "path-inferred"),
                None => (None, "unknown"),
            },
        };
        Ok(BinaryIdentity {
            file,
            version,
            version_source,
            profile,
            profile_source: profile_source.to_owned(),
        })
    }
}

/// Infer the Cargo profile from a path component.
///
/// The last matching component wins, so
/// `/tmp/debug/target/release/hapx` is a release build while
/// `/tmp/release-notes/target/debug/hapx` is a debug build.
pub fn infer_profile(path: &Path) -> Option<Profile> {
    let mut profile = None;
    for component in path.components() {
        if let std::path::Component::Normal(value) = component
            && let Some(value) = value.to_str()
        {
            match value {
                "debug" => profile = Some(Profile::Debug),
                "release" => profile = Some(Profile::Release),
                _ => {}
            }
        }
    }
    profile
}

/// Streaming SHA-256 and byte count of a file.
pub fn sha256_file(path: &Path) -> Result<(String, u64)> {
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("cannot open {} for hashing", path.display()))?;
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("cannot read {} while hashing", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size += read as u64;
    }
    Ok((format!("{:x}", hasher.finalize()), size))
}

/// SHA-256 of a byte slice.
pub fn sha256_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Run `<binary> --version` with a bounded wait.
///
/// The probe uses the same public CLI a user does; it does not parse the
/// binary. A failed or slow probe is recorded as the reason, never as a guessed
/// version.
fn probe_version(binary: &Path) -> (Option<String>, String) {
    let mut child = match Command::new(binary)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => return (None, format!("unavailable: {error}")),
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_reader = thread::spawn(move || read_to_end_bounded(stdout));
    let stderr_reader = thread::spawn(move || read_to_end_bounded(stderr));
    let deadline = Instant::now() + VERSION_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(error) => return (None, format!("unavailable: {error}")),
        }
    };
    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    let Some(status) = status else {
        return (
            None,
            format!("unavailable: --version did not finish within {VERSION_TIMEOUT:?}"),
        );
    };
    if !status.success() {
        let error = String::from_utf8_lossy(&stderr);
        return (
            None,
            format!(
                "unavailable: --version exited {}: {}",
                status.code().unwrap_or(-1),
                error.trim()
            ),
        );
    }
    let text = String::from_utf8_lossy(&stdout);
    let Some(line) = text.lines().map(str::trim).find(|line| !line.is_empty()) else {
        return (None, "unavailable: --version printed no line".to_owned());
    };
    let line = if line.chars().count() > VERSION_LIMIT {
        format!("{}…", line.chars().take(VERSION_LIMIT).collect::<String>())
    } else {
        line.to_owned()
    };
    (Some(line), "cli --version".to_owned())
}

fn read_to_end_bounded(pipe: Option<impl Read>) -> Vec<u8> {
    let Some(mut pipe) = pipe else {
        return Vec::new();
    };
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        match pipe.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                if bytes.len() < 64 * 1024 {
                    bytes.extend_from_slice(&buffer[..read]);
                }
            }
        }
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_script(directory: &Path, name: &str, body: &str) -> PathBuf {
        let path = directory.join(name);
        std::fs::write(&path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&path, permissions).unwrap();
        }
        path
    }

    #[test]
    fn sha256_matches_a_known_vector_and_counts_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("bytes");
        std::fs::write(&path, b"abc").unwrap();
        let (digest, size) = sha256_file(&path).unwrap();
        assert_eq!(
            digest,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(size, 3);
        assert_eq!(sha256_bytes(b"abc"), digest);
    }

    #[test]
    fn profile_inference_uses_the_last_debug_or_release_component() {
        assert_eq!(
            infer_profile(Path::new("/tmp/debug/target/release/hapx")),
            Some(Profile::Release)
        );
        assert_eq!(
            infer_profile(Path::new("/tmp/release-notes/target/debug/hapx")),
            Some(Profile::Debug)
        );
        assert_eq!(infer_profile(Path::new("/tmp/release-notes/hapx")), None);
    }

    #[test]
    #[cfg(unix)]
    fn explicit_profile_wins_and_version_comes_from_the_public_cli() {
        let directory = tempfile::tempdir().unwrap();
        let script = write_script(
            directory.path(),
            "fake-hapx",
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'hapx 9.9.9'; fi\n",
        );
        let identity = BinaryIdentity::detect(&script, ProfileArgument::Release).unwrap();
        assert_eq!(identity.profile, Some(Profile::Release));
        assert_eq!(identity.profile_source, "explicit --server-profile");
        assert_eq!(identity.version.as_deref(), Some("hapx 9.9.9"));
        assert_eq!(identity.version_source, "cli --version");
        assert_eq!(
            identity.file.size_bytes,
            std::fs::metadata(&script).unwrap().len()
        );
    }

    #[test]
    fn auto_profile_is_inferred_from_the_path_and_unknown_is_recorded() {
        let directory = tempfile::tempdir().unwrap();
        let debug_dir = directory.path().join("target/debug");
        std::fs::create_dir_all(&debug_dir).unwrap();
        let script = write_script(&debug_dir, "hapx", "#!/bin/sh\nexit 0\n");
        let identity = BinaryIdentity::detect(&script, ProfileArgument::Auto).unwrap();
        assert_eq!(identity.profile, Some(Profile::Debug));
        assert_eq!(identity.profile_source, "path-inferred");

        let other_dir = directory.path().join("bin");
        std::fs::create_dir_all(&other_dir).unwrap();
        let other = write_script(&other_dir, "hapx", "#!/bin/sh\nexit 0\n");
        let identity = BinaryIdentity::detect(&other, ProfileArgument::Auto).unwrap();
        assert_eq!(identity.profile, None);
        assert_eq!(identity.profile_source, "unknown");
        assert_eq!(identity.version, None);
        assert!(identity.version_source.starts_with("unavailable:"));
    }

    #[test]
    fn a_missing_binary_is_an_error_not_an_empty_identity() {
        let directory = tempfile::tempdir().unwrap();
        let error =
            BinaryIdentity::detect(&directory.path().join("missing"), ProfileArgument::Auto)
                .unwrap_err();
        assert!(format!("{error:#}").contains("canonicalize"));
    }
}
