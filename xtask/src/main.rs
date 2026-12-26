use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use memchr::memmem;
use semver::Version;
use sha2::{Digest, Sha256};
use tempfile::tempdir;
use toml_edit::{Array, DocumentMut, value};

mod changelog;
mod notice;
mod release_pr;

const TARGETS: [&str; 3] = [
    "x86_64-unknown-linux-gnu",
    "aarch64-apple-darwin",
    "x86_64-pc-windows-msvc",
];

fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    let command = args.next();
    let task = args.next();
    let target = args.next();
    match (
        command.as_deref(),
        task.as_deref(),
        target.as_deref(),
        args.next(),
    ) {
        (Some("release"), Some("version"), None, None) => resolve_version(),
        (Some("release"), Some("package"), None, None) => build_package(),
        (Some("release"), Some("draft"), None, None) => create_draft(),
        (Some("release"), Some("pr"), None, None) => release_pr::sync(),
        (Some("release"), Some("notice"), Some(target), None) => {
            print!("{}", notice::generate(target)?);
            Ok(())
        }
        _ => bail!(
            "Usage:\n  cargo run --locked -p xtask -- release <version|package|draft|pr|notice TARGET>"
        ),
    }
}

fn manifest() -> Result<DocumentMut> {
    fs::read_to_string("Cargo.toml")?
        .parse()
        .context("parse workspace Cargo.toml")
}

fn workspace_version(manifest: &DocumentMut) -> Result<Version> {
    let version = manifest["workspace"]["package"]["version"]
        .as_str()
        .context("Cargo.toml is missing workspace.package.version")?;
    version.parse().context("invalid workspace version")
}

fn update_workspace_version(mut manifest: DocumentMut, version: &Version) -> Result<()> {
    manifest["workspace"]["package"]["version"] = value(version.to_string());
    fs::write("Cargo.toml", manifest.to_string())?;
    run(Command::new("cargo").args(["update", "--workspace"]))
}

fn tag_version() -> Result<Version> {
    let reference = env::var("GITHUB_REF")?;
    reference
        .strip_prefix("refs/tags/v")
        .context("release builds require a v-prefixed version tag")?
        .parse()
        .with_context(|| format!("invalid release tag {reference:?}"))
}

fn resolve_version() -> Result<()> {
    let source = workspace_version(&manifest()?)?;
    let version = match env::var("GITHUB_EVENT_NAME")?.as_str() {
        "push" => {
            let tag = tag_version()?;
            ensure!(
                tag == source,
                "tag v{tag} does not match Cargo.toml version {source}"
            );
            tag
        }
        "workflow_dispatch" => {
            let requested = env::var("REQUESTED_VERSION").unwrap_or_default();
            if requested.trim().is_empty() {
                source
            } else {
                requested
                    .trim()
                    .parse()
                    .context("invalid temporary version")?
            }
        }
        event => bail!("unsupported release event {event:?}"),
    };

    let mut output = OpenOptions::new()
        .create(true)
        .append(true)
        .open(env::var_os("GITHUB_OUTPUT").context("missing GITHUB_OUTPUT")?)?;
    writeln!(output, "version={version}")?;
    writeln!(output, "archive_version={}", archive_version(&version))?;
    println!("Building hapx {version}");
    Ok(())
}

fn build_package() -> Result<()> {
    let version: Version = env::var("RELEASE_VERSION")?.parse()?;
    let target = env::var("RUST_TARGET")?;
    ensure!(
        TARGETS.contains(&target.as_str()),
        "unsupported release target {target:?}"
    );

    let manifest = manifest()?;
    if workspace_version(&manifest)? != version {
        ensure!(
            env::var("GITHUB_EVENT_NAME")? == "workflow_dispatch",
            "only manual builds can override the workspace version"
        );
        update_workspace_version(manifest, &version)?;
    }

    let root = env::current_dir()?;
    let build_dir = root.join("target");
    let sysroot = output(Command::new("rustc").args(["--print", "sysroot"]))?;
    let prefixes = path_prefixes(&root, &build_dir, Path::new(&sysroot))?;
    let notice = notice::generate(&target)?;
    let mut ordered: Vec<_> = prefixes.iter().collect();
    // rustc uses the last match, so specific directories go after their parents.
    ordered.sort_by_key(|(prefix, _)| prefix.len());
    let mut rustflags = Array::new();
    for (prefix, mapped) in ordered {
        rustflags.push(format!("--remap-path-prefix={prefix}={mapped}"));
    }
    let windows = target.ends_with("-windows-msvc");
    if windows {
        rustflags.push("-C");
        rustflags.push("link-arg=/PDBALTPATH:hapx.pdb");
    }

    let commit = output(Command::new("git").args(["rev-parse", "HEAD"]))?;
    // Target-specific flags are combined with the Linux frame-pointer config.
    run(Command::new("cargo")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS")
        .env("HAPX_BUILD_ID", commit)
        .args([
            "--config",
            &format!("target.\"{target}\".rustflags={rustflags}"),
        ])
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "hapx",
            "--bin",
            "hapx",
        ])
        .args(["--target", &target, "--jobs", "2", "--target-dir"])
        .arg(&build_dir))?;

    let name = if windows { "hapx.exe" } else { "hapx" };
    let executable = build_dir.join(&target).join("release").join(name);
    let dist = root.join("dist");
    fs::create_dir_all(&dist)?;
    let destination = dist.join(archive_name(&version, &target));
    package_and_verify(
        &executable,
        &destination,
        name,
        windows,
        &prefixes,
        &version,
        &notice,
    )?;
    println!("Packaged {}", destination.display());
    Ok(())
}

fn path_prefixes(
    root: &Path,
    build: &Path,
    sysroot: &Path,
) -> Result<BTreeMap<String, &'static str>> {
    let home = env::home_dir().context("could not locate the build user's home directory")?;
    let cargo_home = env::var_os("CARGO_HOME").map_or_else(|| home.join(".cargo"), PathBuf::from);
    let mut locations = vec![
        (home, "/__build_home__"),
        (root.to_owned(), "/src/hapx"),
        (cargo_home, "/cargo"),
        (sysroot.to_owned(), "/rust-toolchain"),
        (build.to_owned(), "/build"),
    ];
    for (key, mapping) in [
        ("GITHUB_WORKSPACE", "/src/hapx"),
        ("RUNNER_TEMP", "/runner-temp"),
        ("RUNNER_TOOL_CACHE", "/runner-tools"),
    ] {
        if let Some(path) = env::var_os(key).filter(|path| !path.is_empty()) {
            locations.push((PathBuf::from(path), mapping));
        }
    }

    let mut prefixes = BTreeMap::new();
    for (path, mapping) in locations {
        let path = std::path::absolute(path)?;
        let resolved = path.canonicalize().unwrap_or_else(|_| path.clone());
        for spelling in [path, resolved] {
            let text = spelling.to_str().context("build path is not UTF-8")?;
            prefixes.insert(text.to_owned(), mapping);
            if cfg!(windows) {
                let standard = text.strip_prefix(r"\\?\").unwrap_or(text);
                if standard.as_bytes().get(1) == Some(&b':') {
                    let (drive, suffix) = standard.split_at(1);
                    for drive in [drive.to_ascii_lowercase(), drive.to_ascii_uppercase()] {
                        let path = format!("{drive}{suffix}");
                        prefixes.insert(path.clone(), mapping);
                        prefixes.insert(path.replace('\\', "/"), mapping);
                        prefixes.insert(format!(r"\\?\{path}"), mapping);
                    }
                }
            }
        }
    }
    Ok(prefixes)
}

fn archive_version(version: &Version) -> String {
    version.to_string().replace('+', "_")
}

fn archive_name(version: &Version, target: &str) -> String {
    let extension = if target.ends_with("-windows-msvc") {
        "zip"
    } else {
        "tar.gz"
    };
    format!("hapx-{}-{target}.{extension}", archive_version(version))
}

fn package_and_verify(
    executable: &Path,
    destination: &Path,
    name: &str,
    windows: bool,
    prefixes: &BTreeMap<String, &str>,
    version: &Version,
    notice: &str,
) -> Result<()> {
    let staging = tempdir()?;
    fs::copy(executable, staging.path().join(name))?;
    let files = ["LICENSE", "NOTICE", name];
    fs::copy("LICENSE", staging.path().join("LICENSE"))?;
    fs::write(staging.path().join("NOTICE"), notice)?;

    let mut tar = Command::new("tar");
    // BSD tar selects ZIP by suffix on Windows. Normalize ownership on Unix tarballs.
    if windows {
        tar.args(["-acf"]);
    } else if cfg!(target_os = "macos") {
        tar.args([
            "--uid",
            "0",
            "--gid",
            "0",
            "--numeric-owner",
            "--format",
            "ustar",
            "-czf",
        ])
        .env("COPYFILE_DISABLE", "1");
    } else {
        tar.args([
            "--owner=0",
            "--group=0",
            "--numeric-owner",
            "--format=ustar",
            "-czf",
        ]);
    }
    run(tar.arg(destination).current_dir(staging.path()).args(files))?;

    let listing = output(Command::new("tar").arg("-tf").arg(destination))?;
    let mut members: Vec<_> = listing.lines().collect();
    members.sort_unstable();
    ensure!(
        members == files,
        "unexpected files in release archive: {members:?}"
    );

    let unpacked = tempdir()?;
    run(Command::new("tar")
        .arg("-xf")
        .arg(destination)
        .current_dir(unpacked.path()))?;
    let binary = unpacked.path().join(name);
    verify_paths(&fs::read(&binary)?, prefixes, windows)?;
    let packaged_notice = fs::read(unpacked.path().join("NOTICE"))?;
    ensure!(
        packaged_notice == notice.as_bytes(),
        "packaged NOTICE differs from generated notice"
    );
    verify_paths(&packaged_notice, prefixes, false).context("verify packaged NOTICE")?;
    let reported = output(Command::new(binary).arg("--version"))?;
    ensure!(
        reported == format!("hapx {version} (release)"),
        "unexpected packaged version {reported:?}"
    );
    println!("Verified {reported}");
    Ok(())
}

fn verify_paths(binary: &[u8], prefixes: &BTreeMap<String, &str>, windows: bool) -> Result<()> {
    let lowered = binary.to_ascii_lowercase();
    for prefix in prefixes.keys() {
        let prefix_lower = prefix.to_ascii_lowercase();
        let utf16: Vec<_> = prefix_lower
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        ensure!(
            memmem::find(&lowered, prefix_lower.as_bytes()).is_none()
                && memmem::find(&lowered, &utf16).is_none(),
            "build-machine path found in release artifact: {prefix}"
        );
    }
    if windows {
        // A CodeView RSDS record places its PDB path after the 16-byte GUID and 4-byte age.
        for index in memmem::find_iter(&lowered, b"rsds") {
            if let Some(path) = lowered
                .get(index + 24..)
                .and_then(|bytes| bytes.split(|&b| b == 0).next())
            {
                let drive = matches!(path, [letter, b':', b'\\' | b'/', ..] if letter.is_ascii_alphabetic());
                ensure!(
                    !path.ends_with(b".pdb") || !(drive || path.starts_with(br"\\")),
                    "absolute PDB path found in packaged hapx.exe"
                );
            }
        }
    }
    Ok(())
}

fn create_draft() -> Result<()> {
    ensure!(
        env::var("GITHUB_EVENT_NAME")? == "push",
        "release drafts require a tag push"
    );
    let version: Version = env::var("RELEASE_VERSION")?.parse()?;
    ensure!(
        tag_version()? == version,
        "release tag and artifact version differ"
    );
    let tag = format!("v{version}");
    let repo = env::var("GITHUB_REPOSITORY")?;
    let files = TARGETS.map(|target| archive_name(&version, target));
    let dist = Path::new("dist");
    let mut checksums = Vec::new();
    for name in &files {
        let bytes =
            fs::read(dist.join(name)).with_context(|| format!("read release asset {name}"))?;
        writeln!(checksums, "{:x}  {name}", Sha256::digest(bytes))?;
    }
    fs::write(dist.join("SHA256SUMS"), checksums)?;

    let existing = Command::new("gh")
        .args([
            "release", "view", &tag, "--repo", &repo, "--json", "isDraft", "--jq", ".isDraft",
        ])
        .output()
        .context("inspect GitHub Release")?;
    let mut gh = Command::new("gh");
    gh.current_dir(dist);
    let _notes_file = if existing.status.success() {
        ensure!(
            existing.stdout.trim_ascii() == b"true",
            "release {tag} has already been published"
        );
        gh.args(["release", "upload", &tag, "--repo", &repo, "--clobber"]);
        None
    } else {
        gh.args([
            "release",
            "create",
            &tag,
            "--repo",
            &repo,
            "--draft",
            "--verify-tag",
        ])
        .args(["--title", &tag]);
        if !version.pre.is_empty() {
            gh.arg("--prerelease");
        }
        let notes = changelog::draft_notes(&version)?;
        if let Some(notes) = &notes {
            gh.arg("--notes-file").arg(notes.path());
        } else {
            gh.arg("--generate-notes");
        }
        notes
    };
    run(gh.args(files).arg("SHA256SUMS"))
}

fn run(command: &mut Command) -> Result<()> {
    let status = command
        .status()
        .with_context(|| format!("run {command:?}"))?;
    ensure!(status.success(), "{command:?} exited with {status}");
    Ok(())
}

fn output(command: &mut Command) -> Result<String> {
    let result = command
        .output()
        .with_context(|| format!("run {command:?}"))?;
    ensure!(
        result.status.success(),
        "{command:?} exited with {}: {}",
        result.status,
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(String::from_utf8(result.stdout)?.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_utf8_and_utf16_build_paths() {
        let path = r"C:\Build\Workspace";
        let prefixes = BTreeMap::from([(path.to_owned(), "/src/hapx")]);
        let utf16: Vec<_> = path.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert!(verify_paths(br"c:\build\workspace\src\main.rs", &prefixes, true).is_err());
        assert!(verify_paths(&utf16, &prefixes, true).is_err());
        assert!(verify_paths(b"/src/hapx/src/main.rs", &prefixes, true).is_ok());
    }

    #[test]
    fn checks_pdb_paths_outside_the_remapped_directories() {
        let mut record = b"RSDS".to_vec();
        record.extend([0; 20]);
        let mut absolute = record.clone();
        absolute.extend(b"D:\\obj\\hapx.pdb\0");
        assert!(verify_paths(&absolute, &BTreeMap::new(), true).is_err());

        record.extend(b"hapx.pdb\0");
        assert!(verify_paths(&record, &BTreeMap::new(), true).is_ok());
    }
}
