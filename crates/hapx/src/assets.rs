use std::{fs, path::Path};

use anyhow::{Result, anyhow};
use include_dir::{Dir, include_dir};

pub static HAPX_SKILL: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/assets/skills/hapx");
pub static PROJECT_TEMPLATES: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/assets/templates");

pub fn project_template(name: &str) -> Result<&'static Dir<'static>> {
    PROJECT_TEMPLATES
        .get_dir(name)
        .ok_or_else(|| anyhow!("embedded project template `{name}` was not found"))
}

pub fn write_embedded_dir(
    directory: &Dir<'_>,
    destination: &Path,
    substitutions: &[(&str, &str)],
) -> Result<()> {
    write_files(directory, directory.path(), destination, substitutions)
}

fn write_files(
    directory: &Dir<'_>,
    embedded_root: &Path,
    destination: &Path,
    substitutions: &[(&str, &str)],
) -> Result<()> {
    for file in directory.files() {
        let relative = file.path().strip_prefix(embedded_root)?;
        let path = destination.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let contents = match std::str::from_utf8(file.contents()) {
            Ok(text) => substitutions
                .iter()
                .fold(text.to_owned(), |rendered, (key, value)| {
                    rendered.replace(key, value)
                })
                .into_bytes(),
            Err(_) => file.contents().to_vec(),
        };
        fs::write(path, contents)?;
    }
    for child in directory.dirs() {
        write_files(child, embedded_root, destination, substitutions)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_directories_contain_expected_files() {
        assert!(HAPX_SKILL.get_file("SKILL.md").is_some());
        let application_arkts = project_template("application-arkts").unwrap();
        assert!(
            application_arkts
                .get_file("application-arkts/.gitignore")
                .is_some()
        );
        assert!(
            application_arkts
                .get_file("application-arkts/entry/src/main/ets/pages/Index.ets")
                .is_some()
        );
        let native_cpp = project_template("application-native-cpp").unwrap();
        assert!(
            native_cpp
                .get_file("application-native-cpp/entry/src/main/cpp/napi_init.cpp")
                .is_some()
        );
        let native_rust = project_template("application-native-rust").unwrap();
        assert!(
            native_rust
                .get_file("application-native-rust/entry/src/main/rs/lib.rs")
                .is_some()
        );
        assert!(
            native_rust
                .get_file("application-native-rust/entry/src/main/cpp/.gitkeep")
                .is_some()
        );
    }

    #[test]
    fn writes_nested_files_and_applies_substitutions() {
        let destination = tempfile::tempdir().unwrap();
        write_embedded_dir(
            project_template("application-arkts").unwrap(),
            destination.path(),
            &[
                ("{{api_version}}", "5.1.0(18)"),
                ("{{model_version}}", "6.0.0"),
            ],
        )
        .unwrap();

        let profile = fs::read_to_string(destination.path().join("build-profile.json5")).unwrap();
        assert!(profile.contains("5.1.0(18)"));
        assert!(
            destination
                .path()
                .join("entry/src/main/ets/pages/Index.ets")
                .is_file()
        );
    }
}
