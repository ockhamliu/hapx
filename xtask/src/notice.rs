use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::{TARGETS, run};

#[derive(Deserialize)]
struct Report {
    licenses: Vec<License>,
}

#[derive(Deserialize)]
struct License {
    id: String,
    name: String,
    text: String,
    used_by: Vec<UsedBy>,
}

#[derive(Deserialize)]
struct UsedBy {
    #[serde(rename = "crate")]
    package: Package,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: String,
    source: Option<String>,
    manifest_path: PathBuf,
}

pub(crate) fn generate(target: &str) -> Result<String> {
    ensure!(
        TARGETS.contains(&target),
        "unsupported release target {target:?}"
    );
    let temporary = tempfile::tempdir()?;
    let report_path = temporary.path().join("licenses.json");
    let mut cargo = Command::new("cargo");
    cargo
        .args([
            "about",
            "generate",
            "--manifest-path",
            "crates/hapx/Cargo.toml",
        ])
        .args(["--config", "xtask/about.toml", "--target", target])
        .args(["--locked", "--fail", "--format", "json", "--output-file"])
        .arg(&report_path);
    if env::var("CARGO_NET_OFFLINE").is_ok_and(|value| value == "true") {
        cargo.arg("--offline");
    }
    run(&mut cargo).context("generate dependency licenses with cargo-about 0.9.3")?;

    let report: Report = serde_json::from_slice(&fs::read(report_path)?)
        .context("read cargo-about license report")?;
    let base = fs::read_to_string("NOTICE").context("read the repository NOTICE")?;
    render(base, &report, target)
}

fn render(mut notice: String, report: &Report, target: &str) -> Result<String> {
    let mut packages = BTreeMap::new();
    writeln!(
        notice,
        "\n\nThird-party licenses and notices\nTarget: {target}"
    )?;
    for license in &report.licenses {
        let mut used_by = BTreeSet::new();
        for package in license.used_by.iter().map(|used| &used.package) {
            let Some(source) = &package.source else {
                continue;
            };
            let key = (package.name.as_str(), package.version.as_str());
            if used_by.insert(key) {
                packages.entry(key).or_insert((package, source));
            }
        }
        if used_by.is_empty() {
            continue;
        }

        writeln!(notice, "\n{} ({})", license.name, license.id)?;
        writeln!(notice, "Applies to:")?;
        for (name, version) in used_by {
            writeln!(notice, "- {name} {version}")?;
        }
        writeln!(notice, "\n{}", license.text.trim_end())?;
    }
    ensure!(
        !packages.is_empty(),
        "cargo-about reported no third-party licenses"
    );

    writeln!(notice, "\nThird-party source packages")?;
    for ((name, version), (_, source)) in &packages {
        if source.as_str() == "registry+https://github.com/rust-lang/crates.io-index" {
            writeln!(
                notice,
                "- {name} {version}: https://crates.io/crates/{name}/{version}"
            )?;
        }
    }

    let mut wrote_notices = false;
    for ((name, version), (package, _)) in packages {
        let directory = package
            .manifest_path
            .parent()
            .context("dependency manifest has no parent")?;
        for path in notice_files(directory)? {
            if !wrote_notices {
                writeln!(notice, "\nDependency notices")?;
                wrote_notices = true;
            }
            let filename = path
                .file_name()
                .and_then(|name| name.to_str())
                .context("invalid NOTICE filename")?;
            let text = fs::read_to_string(&path)
                .with_context(|| format!("read {name} {version} {filename}"))?;
            writeln!(
                notice,
                "\n{name} {version} — {filename}\n\n{}",
                text.trim_end()
            )?;
        }
    }
    Ok(notice)
}

fn notice_files(directory: &Path) -> Result<Vec<PathBuf>> {
    let mut notices = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_name().to_str().is_some_and(|name| {
            ["NOTICE", "NOTICE.txt", "NOTICE.md"]
                .iter()
                .any(|expected| name.eq_ignore_ascii_case(expected))
        }) && entry.file_type()?.is_file()
        {
            notices.push(entry.path());
        }
    }
    notices.sort_unstable();
    Ok(notices)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_the_base_and_includes_dependency_notices_without_local_paths() -> Result<()> {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("NOTICE.txt"),
            "Upstream attribution\n",
        )?;
        let report = Report {
            licenses: vec![License {
                id: "MIT".into(),
                name: "MIT License".into(),
                text: "License body".into(),
                used_by: vec![UsedBy {
                    package: Package {
                        name: "example".into(),
                        version: "1.2.3".into(),
                        source: Some(
                            "registry+https://github.com/rust-lang/crates.io-index".into(),
                        ),
                        manifest_path: directory.path().join("Cargo.toml"),
                    },
                }],
            }],
        };
        let base = "Project notice\r\n";
        let notice = render(base.into(), &report, "aarch64-apple-darwin")?;
        assert!(notice.starts_with(base));
        assert!(notice.contains("License body"));
        assert!(notice.contains("https://crates.io/crates/example/1.2.3"));
        assert!(notice.contains("example 1.2.3 — NOTICE.txt\n\nUpstream attribution"));
        assert!(!notice.contains(directory.path().to_str().unwrap()));
        Ok(())
    }
}
