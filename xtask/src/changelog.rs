use std::collections::BTreeMap;
use std::fmt::Write;
use std::fs;
use std::io::Write as _;

use anyhow::{Context, Result};
use semver::Version;
use toml_edit::DocumentMut;

pub(crate) const FILE: &str = "CHANGELOG.md";

enum Entries<'a> {
    Skip,
    Missing,
    Invalid,
    Notes(Vec<(&'a str, &'a str)>),
}

pub(crate) struct Changelog {
    pub markdown: String,
    pub needs_review: Vec<u64>,
}

fn parse(body: &str) -> Entries<'_> {
    let mut tail: Vec<_> = body
        .trim_end()
        .lines()
        .rev()
        .map_while(|line| line.strip_prefix("Changelog:").map(str::trim))
        .collect();
    if tail == ["NA"] {
        return Entries::Skip;
    }
    if tail.is_empty() || tail == [""] {
        return Entries::Missing;
    }
    tail.reverse();

    let mut notes = Vec::new();
    for line in tail {
        let Some((module, description)) =
            line.strip_prefix('[').and_then(|line| line.split_once(']'))
        else {
            return Entries::Invalid;
        };
        let description = description.trim();
        if !module.starts_with(|c: char| c.is_ascii_lowercase())
            || !module
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            || description.is_empty()
        {
            return Entries::Invalid;
        }
        notes.push((module, description));
    }
    Entries::Notes(notes)
}

pub(crate) fn collect<'a>(
    repo: &str,
    pulls: impl IntoIterator<Item = (u64, &'a str)>,
) -> Result<Changelog> {
    let config: DocumentMut = include_str!("../changelog.toml")
        .parse()
        .context("read xtask/changelog.toml")?;
    let modules = config["modules"]
        .as_table()
        .context("missing [modules] in changelog configuration")?;
    let mut groups = BTreeMap::<&str, Vec<(u64, &str)>>::new();
    let mut needs_review = Vec::new();
    for (number, body) in pulls {
        match parse(body) {
            Entries::Skip => {}
            Entries::Missing | Entries::Invalid => needs_review.push(number),
            Entries::Notes(entries)
                if entries
                    .iter()
                    .all(|(module, _)| modules.contains_key(module)) =>
            {
                for (module, description) in entries {
                    groups
                        .entry(module)
                        .or_default()
                        .push((number, description));
                }
            }
            Entries::Notes(_) => needs_review.push(number),
        }
    }

    let mut markdown = String::new();
    for (module, heading) in modules {
        let Some(entries) = groups.remove(module) else {
            continue;
        };
        let title = heading
            .as_str()
            .with_context(|| format!("invalid changelog title for module {module}"))?;
        if !markdown.is_empty() {
            markdown.push('\n');
        }
        writeln!(markdown, "### {title}\n")?;
        for (number, description) in entries {
            writeln!(
                markdown,
                "- {description} ([#{number}](https://github.com/{repo}/pull/{number}))"
            )?;
        }
    }
    Ok(Changelog {
        markdown,
        needs_review,
    })
}

pub(crate) fn write_snapshot(version: &Version, markdown: &str) -> Result<bool> {
    let contents = if markdown.is_empty() {
        format!("# Changelog\n\n{}\n", heading(version))
    } else {
        format!("# Changelog\n\n{}\n\n{markdown}", heading(version))
    };
    if read().ok().as_deref() == Some(&contents) {
        return Ok(false);
    }
    fs::write(FILE, contents).with_context(|| format!("write {FILE}"))?;
    Ok(true)
}

pub(crate) fn draft_notes(version: &Version) -> Result<Option<tempfile::NamedTempFile>> {
    let markdown = section(&read()?, version);
    if markdown.is_empty() {
        return Ok(None);
    }
    let mut notes = tempfile::NamedTempFile::new()?;
    writeln!(notes, "## Changelog\n\n{markdown}\n")?;
    Ok(Some(notes))
}

fn section(contents: &str, version: &Version) -> String {
    let heading = heading(version);
    contents
        .lines()
        .skip_while(|line| *line != heading)
        .skip(1)
        .take_while(|line| !line.starts_with("## "))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

fn heading(version: &Version) -> String {
    format!("## v{version}")
}

fn read() -> Result<String> {
    match fs::read_to_string(FILE) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        result => result.with_context(|| format!("read {FILE}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_multiple_bottom_lines_from_one_pull_request() -> Result<()> {
        let notes = collect(
            "example/hapx",
            [
                (
                    42,
                    "Summary\r\n\r\nChangelog: [lsp] Improved navigation.\r\nChangelog: [check] Reports the missing SDK.\r\n\r\n",
                ),
                (43, "Changelog: NA\n"),
                (44, "Changelog: [fmt]\nThis wrapped onto another line."),
                (45, "Changelog: NA\nChangelog: [check] Mixed with NA."),
                (
                    46,
                    "Changelog: [old] Before a blank line.\n\nChangelog: [check] Trailing entry.\n",
                ),
                (47, "Changelog: [unknown] Unregistered module.\n"),
            ],
        )?;
        assert_eq!(notes.needs_review, [44, 45, 47]);
        assert_eq!(
            notes.markdown,
            "### Check\n\n- Reports the missing SDK. ([#42](https://github.com/example/hapx/pull/42))\n- Trailing entry. ([#46](https://github.com/example/hapx/pull/46))\n\n### ArkTS LSP\n\n- Improved navigation. ([#42](https://github.com/example/hapx/pull/42))\n"
        );
        Ok(())
    }

    #[test]
    fn extracts_only_the_requested_version() {
        let notes = "# Changelog\n\n## v0.0.2\n\n### Check\n\n- New note.\n";
        assert_eq!(
            section(notes, &Version::new(0, 0, 2)),
            "### Check\n\n- New note."
        );
        assert_eq!(section(notes, &Version::new(0, 0, 3)), "");
    }

    #[test]
    fn snapshot_contains_only_the_current_release() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let previous = std::env::current_dir()?;
        std::env::set_current_dir(directory.path())?;
        let result = (|| {
            fs::write(FILE, "# Changelog\n\n## v0.0.1\n\n- Previous release.\n")?;
            assert!(write_snapshot(
                &Version::new(0, 0, 2),
                "### Check\n\n- Current release.\n"
            )?);
            let contents = fs::read_to_string(FILE)?;
            assert!(contents.contains("## v0.0.2"));
            assert!(!contents.contains("v0.0.1"));
            assert!(write_snapshot(&Version::new(0, 0, 3), "")?);
            let contents = fs::read_to_string(FILE)?;
            assert_eq!(contents, "# Changelog\n\n## v0.0.3\n");
            Ok(())
        })();
        std::env::set_current_dir(previous)?;
        result
    }
}
