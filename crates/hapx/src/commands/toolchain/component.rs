use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context as _, Result, bail};

use crate::context::Context;
use crate::output::{self, Status};
use crate::process;
use crate::toolchain::{Toolchain, ToolchainStore};

use super::{ComponentCommand, ComponentName};

const COMPONENT_HEADERS: &[&str] = &["NAME", "PATH", "STATUS"];

const COMPONENT_FIELDS: &[output::Field] = &[
    output::field("name", "string", "Component name"),
    output::field(
        "path",
        "string",
        "hapx-managed component entry; status indicates availability",
    ),
    output::field("status", "string", "ok, available, or missing"),
];

pub(super) fn component(
    store: &ToolchainStore,
    command: ComponentCommand,
    context: &Context,
) -> Result<()> {
    let owner = context
        .requested_toolchain
        .as_deref()
        .context("--toolchain NAME is required for component commands")?;
    let tc = store.find_selected_registration(owner)?;
    match command {
        ComponentCommand::List(args) => {
            let structured = output::JsonOutput::new(
                COMPONENT_FIELDS,
                args.json,
                args.jq,
                "toolchain component list",
            )?;
            render_components(&tc, structured, context)
        }
        ComponentCommand::View(args) => {
            let structured = output::JsonOutput::new(
                COMPONENT_FIELDS,
                args.json.json,
                args.json.jq,
                "toolchain component view",
            )?;
            render_one_component(&tc, args.name, structured, context)
        }
        ComponentCommand::Check(args) => {
            let structured = output::JsonOutput::new(
                COMPONENT_FIELDS,
                args.json.json,
                args.json.jq,
                "toolchain component check",
            )?;
            match args.name {
                Some(name) => render_one_component(&tc, name, structured, context),
                None => render_components(&tc, structured, context),
            }
        }
        ComponentCommand::Link {
            root,
            replace,
            dry_run,
        } => {
            let link = tc.store_dir().join("jre");
            link_jre(&root, &link, replace, dry_run)?;
            if dry_run {
                output::status(
                    context,
                    Status::Checking,
                    format_args!(
                        "link jre {} -> {} (dry run)",
                        link.display(),
                        root.display()
                    ),
                );
                return Ok(());
            }
            output::status(
                context,
                Status::Linked,
                format_args!("jre -> {}", root.display()),
            );
            Ok(())
        }
        ComponentCommand::Unlink { name, dry_run } => {
            let link = tc.store_dir().join(name.as_str());
            unlink_component(&link, dry_run)?;
            if dry_run {
                output::status(
                    context,
                    Status::Checking,
                    format_args!("unlink {} (dry run)", link.display()),
                );
            } else {
                output::status(context, Status::Removed, link.display());
            }
            Ok(())
        }
    }
}

fn link_jre(root: &Path, link: &Path, replace: bool, dry_run: bool) -> Result<()> {
    if !java_path(root).is_file() {
        bail!("{} does not look like a JDK/JRE directory", root.display());
    }
    let link_metadata = match fs::symlink_metadata(link) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).with_context(|| format!("failed to inspect {}", link.display()));
        }
    };
    if link_metadata
        .as_ref()
        .is_some_and(|metadata| !metadata.file_type().is_symlink())
    {
        bail!("{} exists and is not a symbolic link", link.display());
    }
    let link_exists = link_metadata.is_some();
    if link_exists && !replace {
        bail!("jre is already linked; use --replace");
    }
    if dry_run {
        return Ok(());
    }
    if link_exists {
        remove_dir_link(link)?;
    }
    create_link(&root.canonicalize()?, link)?;
    Ok(())
}

fn unlink_component(link: &Path, dry_run: bool) -> Result<()> {
    let metadata = match fs::symlink_metadata(link) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to inspect {}", link.display()));
        }
    };
    if !metadata.file_type().is_symlink() {
        bail!("{} is not a symbolic link", link.display());
    }
    if !dry_run {
        remove_dir_link(link).with_context(|| format!("failed to remove {}", link.display()))?;
    }
    Ok(())
}

fn render_components(
    tc: &Toolchain,
    structured: Option<output::JsonOutput>,
    context: &Context,
) -> Result<()> {
    let rows = [ComponentName::Ide, ComponentName::Clt, ComponentName::Jre]
        .into_iter()
        .map(|name| component_record(tc, name, context))
        .collect::<Result<Vec<_>>>()?;
    let value = serde_json::Value::Array(output::record_values(COMPONENT_HEADERS, &rows));
    match structured {
        Some(output) => output::result(output.format(&value)?),
        None => output::result(format!("{}\n", output::table(COMPONENT_HEADERS, &rows))),
    }
    Ok(())
}

fn render_one_component(
    tc: &Toolchain,
    name: ComponentName,
    structured: Option<output::JsonOutput>,
    context: &Context,
) -> Result<()> {
    let rows = [component_record(tc, name, context)?];
    let value = serde_json::Value::Array(output::record_values(COMPONENT_HEADERS, &rows));
    match structured {
        Some(output) => output::result(output.format(&value)?),
        None => output::result(output::records(COMPONENT_HEADERS, &rows)),
    }
    Ok(())
}

fn component_record(tc: &Toolchain, name: ComponentName, context: &Context) -> Result<Vec<String>> {
    let managed_path = tc.store_dir().join(name.as_str());
    let root = fs::canonicalize(&managed_path).ok();
    let shell_root = if root.is_none() && name == ComponentName::Jre {
        java_home_from_shell(context)?
    } else {
        None
    };
    Ok(component_record_from_roots(
        name,
        &managed_path,
        root,
        shell_root,
    ))
}

fn component_record_from_roots(
    name: ComponentName,
    managed_path: &Path,
    root: Option<PathBuf>,
    shell_root: Option<PathBuf>,
) -> Vec<String> {
    let status = match (root, shell_root) {
        (Some(_), _) => "ok",
        (None, Some(_)) => "available",
        (None, None) => "missing",
    };
    vec![
        name.as_str().into(),
        managed_path.display().to_string(),
        status.into(),
    ]
}

fn java_home_from_shell(context: &Context) -> Result<Option<PathBuf>> {
    if let Some(home) = valid_java_home(env::var_os("JAVA_HOME").map(PathBuf::from)) {
        return Ok(Some(home));
    }
    output::command(context, "java -XshowSettings:properties -version");
    let output = match Command::new("java")
        .args(["-XshowSettings:properties", "-version"])
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("failed to execute java"),
    };
    if !output.status.success() {
        bail!(
            "java exited with status {}",
            process::describe_status(&output.status)
        );
    }
    let settings = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    Ok(valid_java_home(parse_java_home(&settings)))
}

fn parse_java_home(settings: &str) -> Option<PathBuf> {
    settings.lines().find_map(|line| {
        line.trim()
            .strip_prefix("java.home =")
            .map(str::trim)
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
    })
}

fn valid_java_home(home: Option<PathBuf>) -> Option<PathBuf> {
    home.filter(|root| java_path(root).is_file())
}

fn java_path(root: &Path) -> PathBuf {
    let mac = root.join("Contents/Home/bin/java");
    if mac.exists() {
        mac
    } else {
        root.join("bin/java")
    }
}

#[cfg(unix)]
pub(super) fn create_link(target: &Path, link: &Path) -> Result<()> {
    std::os::unix::fs::symlink(target, link).map_err(Into::into)
}
#[cfg(windows)]
pub(super) fn create_link(target: &Path, link: &Path) -> Result<()> {
    std::os::windows::fs::symlink_dir(target, link).map_err(Into::into)
}

/// A directory link is removed with `RemoveDirectory` on Windows and with
/// `unlink` on Unix; `remove_file` reports access denied for the former.
#[cfg(unix)]
fn remove_dir_link(link: &Path) -> std::io::Result<()> {
    fs::remove_file(link)
}
#[cfg(windows)]
fn remove_dir_link(link: &Path) -> std::io::Result<()> {
    fs::remove_dir(link)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_java_home_containing_java() {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir_all(directory.path().join("bin")).unwrap();
        fs::write(directory.path().join("bin/java"), "java\n").unwrap();

        assert_eq!(
            valid_java_home(Some(directory.path().to_path_buf())),
            Some(directory.path().to_path_buf())
        );
    }

    #[test]
    fn rejects_java_home_without_java() {
        let directory = tempfile::tempdir().unwrap();

        assert_eq!(valid_java_home(Some(directory.path().to_path_buf())), None);
    }

    #[test]
    fn parses_java_home_from_runtime_properties() {
        assert_eq!(
            parse_java_home(
                "Property settings:\n    file.encoding = UTF-8\n    java.home = /opt/jdk/home\n"
            ),
            Some(PathBuf::from("/opt/jdk/home"))
        );
    }

    #[test]
    fn reports_environment_java_as_available() {
        assert_eq!(
            component_record_from_roots(
                ComponentName::Jre,
                Path::new("/managed/jre"),
                None,
                Some(PathBuf::from("/usr/bin/java")),
            ),
            vec!["jre", "/managed/jre", "available"]
        );
        assert_eq!(
            component_record_from_roots(
                ComponentName::Jre,
                Path::new("/managed/jre"),
                Some(PathBuf::from("/external/jre")),
                Some(PathBuf::from("/usr/bin/java")),
            ),
            vec!["jre", "/managed/jre", "ok"]
        );
    }

    #[test]
    fn component_records_use_name_and_path_in_text_and_json() {
        let rows = vec![vec![
            "jre".to_owned(),
            "/managed/jre".to_owned(),
            "ok".to_owned(),
        ]];

        let table = output::records(COMPONENT_HEADERS, &rows);
        assert_eq!(table, "jre\npath: /managed/jre\nstatus: ok\n");
        assert!(!table.contains("KIND"));
        assert!(!table.contains("TARGET"));

        let json = output::record_values(COMPONENT_HEADERS, &rows);
        assert_eq!(
            json[0].get("name").and_then(serde_json::Value::as_str),
            Some("jre")
        );
        assert!(json[0].get("kind").is_none());
        assert_eq!(
            json[0].get("path").and_then(serde_json::Value::as_str),
            Some("/managed/jre")
        );
        assert!(json[0].get("target").is_none());
    }

    #[test]
    fn jre_link_lifecycle_validates_dry_runs_duplicates_and_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("jdk-1");
        let second = directory.path().join("jdk-2");
        let link = directory.path().join("managed/jre");
        for root in [&first, &second] {
            fs::create_dir_all(root.join("bin")).unwrap();
            fs::write(root.join("bin/java"), "java").unwrap();
        }
        fs::create_dir_all(link.parent().unwrap()).unwrap();

        link_jre(&first, &link, false, true).unwrap();
        assert!(!link.exists());

        link_jre(&first, &link, false, false).unwrap();
        assert_eq!(
            fs::canonicalize(&link).unwrap(),
            first.canonicalize().unwrap()
        );
        assert!(
            link_jre(&second, &link, false, false)
                .unwrap_err()
                .to_string()
                .contains("already linked")
        );

        link_jre(&second, &link, true, false).unwrap();
        assert_eq!(
            fs::canonicalize(&link).unwrap(),
            second.canonicalize().unwrap()
        );
        unlink_component(&link, true).unwrap();
        assert!(link.exists());
        unlink_component(&link, false).unwrap();
        assert!(!link.exists());
        unlink_component(&link, false).unwrap();

        create_link(&first, &link).unwrap();
        fs::remove_dir_all(&first).unwrap();
        assert!(!link.exists());
        assert!(fs::symlink_metadata(&link).is_ok());
        unlink_component(&link, true).unwrap();
        assert!(fs::symlink_metadata(&link).is_ok());
        unlink_component(&link, false).unwrap();
        assert!(fs::symlink_metadata(&link).is_err());
    }

    #[test]
    fn replacing_a_dangling_jre_link_requires_replace() {
        let directory = tempfile::tempdir().unwrap();
        let removed = directory.path().join("removed-jdk");
        let replacement = directory.path().join("replacement-jdk");
        let link = directory.path().join("managed/jre");
        for root in [&removed, &replacement] {
            fs::create_dir_all(root.join("bin")).unwrap();
            fs::write(root.join("bin/java"), "java").unwrap();
        }
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        create_link(&removed, &link).unwrap();
        fs::remove_dir_all(&removed).unwrap();

        assert!(
            link_jre(&replacement, &link, false, false)
                .unwrap_err()
                .to_string()
                .contains("already linked")
        );
        link_jre(&replacement, &link, true, false).unwrap();
        assert_eq!(
            fs::canonicalize(&link).unwrap(),
            replacement.canonicalize().unwrap()
        );
    }

    #[test]
    fn jre_link_rejects_roots_without_a_java_executable() {
        let directory = tempfile::tempdir().unwrap();
        let link = directory.path().join("managed/jre");

        let error = link_jre(directory.path(), &link, false, false).unwrap_err();

        assert!(error.to_string().contains("does not look like a JDK/JRE"));
        assert!(!link.exists());
    }

    #[test]
    fn component_names_and_missing_records_are_stable() {
        assert_eq!(ComponentName::Ide.as_str(), "ide");
        assert_eq!(ComponentName::Clt.as_str(), "clt");
        assert_eq!(ComponentName::Jre.as_str(), "jre");
        assert_eq!(
            component_record_from_roots(ComponentName::Ide, Path::new("/managed/ide"), None, None),
            ["ide", "/managed/ide", "missing"]
        );
        assert_eq!(parse_java_home("java.home =\njava.version = 21"), None);
        assert_eq!(parse_java_home("no java home here"), None);
    }
}
