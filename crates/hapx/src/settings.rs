//! Configuration scopes, discovery, typed updates and effective registry values.
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use clap::ValueEnum;

use crate::toolchain::{
    HOME_CONFIG_SCHEMA_VERSION, project_key, read_config, validate_home_config_schema,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum Scope {
    #[value(alias = "home")]
    UserProject,
    #[value(alias = "config")]
    ProjectShared,
    #[value(alias = "local-config")]
    ProjectLocal,
    UserDefault,
}

impl Scope {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::UserProject => "user-project",
            Self::ProjectShared => "project-shared",
            Self::ProjectLocal => "project-local",
            Self::UserDefault => "user-default",
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum Key {
    #[value(name = "ohpm.registry")]
    OhpmRegistry,
}

#[derive(Clone, Debug)]
pub(crate) struct Location {
    pub scope: Scope,
    pub path: PathBuf,
    keys: Vec<String>,
}

impl Location {
    pub(crate) fn new(scope: Scope, project: Option<&Path>, user_config: &Path) -> Result<Self> {
        let root = || project.context("this configuration scope requires a HarmonyOS project");
        let (path, keys) = match scope {
            Scope::UserDefault => (
                user_config.to_path_buf(),
                vec!["ohpm".to_owned(), "registry".to_owned()],
            ),
            Scope::UserProject => {
                let key =
                    project_key(root()?).context("cannot determine canonical project path")?;
                (
                    user_config.to_path_buf(),
                    vec![
                        "overrides".to_owned(),
                        key,
                        "ohpm".to_owned(),
                        "registry".to_owned(),
                    ],
                )
            }
            Scope::ProjectShared | Scope::ProjectLocal => (
                root()?.join(".hapx").join(if scope == Scope::ProjectLocal {
                    "config.local.toml"
                } else {
                    "config.toml"
                }),
                vec!["ohpm".to_owned(), "registry".to_owned()],
            ),
        };
        Ok(Self { scope, path, keys })
    }

    fn is_user(&self) -> bool {
        matches!(self.scope, Scope::UserProject | Scope::UserDefault)
    }

    fn read(&self) -> Result<Option<toml::Value>> {
        crate::config_store::target(&self.path)?;
        let value = read_config(&self.path)?;
        if self.is_user()
            && let Some(value) = &value
        {
            validate_home_config_schema(&self.path, value)?;
        }
        Ok(value)
    }

    pub(crate) fn registry(&self) -> Result<Option<String>> {
        let Some(value) = self.read()? else {
            return Ok(None);
        };
        let mut cursor = &value;
        for key in &self.keys {
            let table = cursor.as_table().with_context(|| {
                format!(
                    "{}: configuration section for ohpm.registry must be a table",
                    self.path.display()
                )
            })?;
            let Some(next) = table.get(key) else {
                return Ok(None);
            };
            cursor = next;
        }
        let text = cursor
            .as_str()
            .with_context(|| format!("{}: ohpm.registry must be a string", self.path.display()))?;
        crate::ohpm::validate_registry(text)
            .map(Some)
            .map_err(|error| anyhow::anyhow!("{}: {error}", self.path.display()))
    }

    pub(crate) fn update(&self, key: Key, requested: Option<&str>) -> Result<()> {
        let value = match (key, requested) {
            (Key::OhpmRegistry, Some(value)) => {
                Some(crate::ohpm::validate_registry(value).map_err(anyhow::Error::msg)?)
            }
            (_, None) => None,
        };
        // Refuse unresolved links before reading: absence must not mean a dangling link.
        crate::config_store::target(&self.path)?;
        if !self.path.exists() && value.is_none() {
            return Ok(());
        }
        crate::config_store::with_lock(&self.path, || {
            let original = self.read()?;
            let mut document = original
                .clone()
                .unwrap_or_else(|| toml::Value::Table(Default::default()));
            update_path(&mut document, &self.keys, value.as_deref()).with_context(|| {
                format!("cannot update ohpm.registry in {}", self.path.display())
            })?;
            if self.is_user() && (value.is_some() || original.as_ref() != Some(&document)) {
                document
                    .as_table_mut()
                    .context("configuration must be a table")?
                    .entry("schema_version")
                    .or_insert(toml::Value::Integer(HOME_CONFIG_SCHEMA_VERSION));
            }
            if original.as_ref() == Some(&document) {
                return Ok(());
            }
            crate::config_store::save(&self.path, &document, self.is_user())
        })
    }
}

fn update_path(document: &mut toml::Value, keys: &[String], value: Option<&str>) -> Result<()> {
    let (key, remaining) = keys.split_first().context("configuration key is empty")?;
    let table = document
        .as_table_mut()
        .context("configuration section must be a table")?;
    if remaining.is_empty() {
        if table.get(key).is_some_and(|existing| !existing.is_str()) {
            bail!("ohpm.registry must be a string");
        }
        if let Some(value) = value {
            table.insert(key.clone(), toml::Value::String(value.to_owned()));
        } else {
            table.remove(key);
        }
        return Ok(());
    }
    if !table.contains_key(key) && value.is_none() {
        return Ok(());
    }
    let child = table
        .entry(key.clone())
        .or_insert_with(|| toml::Value::Table(Default::default()));
    update_path(child, remaining, value)?;
    if child.as_table().is_some_and(toml::Table::is_empty) {
        table.remove(key);
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) struct EffectiveRegistry {
    pub value: String,
    pub location: Location,
}

pub(crate) fn effective_registry(
    project: Option<&Path>,
    user_config: &Path,
) -> Result<Option<EffectiveRegistry>> {
    let scopes: &[Scope] = if project.is_some() {
        &[
            Scope::ProjectLocal,
            Scope::ProjectShared,
            Scope::UserProject,
            Scope::UserDefault,
        ]
    } else {
        &[Scope::UserDefault]
    };
    for &scope in scopes {
        let location = Location::new(scope, project, user_config)?;
        if let Some(value) = location.registry()? {
            return Ok(Some(EffectiveRegistry { value, location }));
        }
    }
    Ok(None)
}

pub(crate) fn require_key(key: Key) {
    match key {
        Key::OhpmRegistry => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        fs::create_dir_all(root.join("hvigor")).unwrap();
        fs::write(root.join("hvigor/hvigor-config.json5"), "{}").unwrap();
        (dir, root)
    }

    #[test]
    fn all_layers_round_trip_and_unset_falls_back_without_erasing_neighbors() {
        let (dir, root) = fixture();
        let user = dir.path().join("user/config.toml");
        let key = project_key(&root).unwrap();
        fs::create_dir_all(user.parent().unwrap()).unwrap();
        fs::write(&user, format!("# keep header\nschema_version = 1\n[overrides.'{key}']\n# keep toolchain\ntoolchain = 'original'\n")).unwrap();
        let scopes = [
            Scope::UserDefault,
            Scope::UserProject,
            Scope::ProjectShared,
            Scope::ProjectLocal,
        ];
        for (index, scope) in scopes.into_iter().enumerate() {
            let location = Location::new(scope, Some(&root), &user).unwrap();
            let url = format!("https://layer{index}.example/");
            location.update(Key::OhpmRegistry, Some(&url)).unwrap();
            assert_eq!(location.registry().unwrap().as_deref(), Some(url.as_str()));
            let effective = effective_registry(Some(&root), &user).unwrap().unwrap();
            assert_eq!(effective.value, url);
            assert_eq!(effective.location.scope, scope);
        }
        for scope in scopes.into_iter().rev() {
            let location = Location::new(scope, Some(&root), &user).unwrap();
            location.update(Key::OhpmRegistry, None).unwrap();
            assert!(location.registry().unwrap().is_none());
        }
        assert!(effective_registry(Some(&root), &user).unwrap().is_none());
        let saved = fs::read_to_string(&user).unwrap();
        assert!(saved.contains("# keep header"));
        assert!(saved.contains("# keep toolchain"));
        assert!(saved.contains("toolchain = 'original'"));
        assert_eq!(
            crate::toolchain::home_selection_at(&user, &key)
                .unwrap()
                .as_deref(),
            Some("original")
        );
        assert!(user.parent().unwrap().join("config.schema.json").is_file());
    }

    #[test]
    fn missing_settings_do_not_create_files_and_scopes_require_projects() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("absent/config.toml");
        let default = Location::new(Scope::UserDefault, None, &user).unwrap();
        default.update(Key::OhpmRegistry, None).unwrap();
        assert!(!user.parent().unwrap().exists());
        assert!(effective_registry(None, &user).unwrap().is_none());
        for scope in [
            Scope::UserProject,
            Scope::ProjectShared,
            Scope::ProjectLocal,
        ] {
            assert!(Location::new(scope, None, &user).is_err());
        }
        assert!(default.update(Key::OhpmRegistry, Some("invalid")).is_err());
        assert!(!user.exists());
        default
            .update(Key::OhpmRegistry, Some("https://default.example/"))
            .unwrap();
        assert_eq!(
            effective_registry(None, &user).unwrap().unwrap().value,
            "https://default.example/"
        );
    }

    #[test]
    fn setting_an_unchanged_legacy_value_adds_schema_but_missing_unset_is_a_noop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "# legacy\n[ohpm]\nregistry = 'https://legacy.example/'\n";
        fs::write(&path, original).unwrap();
        let location = Location::new(Scope::UserDefault, None, &path).unwrap();
        let project_location = Location::new(Scope::UserProject, Some(dir.path()), &path).unwrap();
        project_location.update(Key::OhpmRegistry, None).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        location
            .update(Key::OhpmRegistry, Some("https://legacy.example/"))
            .unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("# legacy"));
        assert_eq!(
            saved.parse::<toml::Value>().unwrap()["schema_version"].as_integer(),
            Some(1)
        );
        location
            .update(Key::OhpmRegistry, Some("https://legacy.example/"))
            .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), saved);
    }

    #[test]
    fn malformed_types_versions_and_toml_are_not_overwritten() {
        let (dir, root) = fixture();
        let path = dir.path().join("config.toml");
        let location = Location::new(Scope::UserDefault, None, &path).unwrap();
        for text in [
            "schema_version = 2",
            "schema_version = 'one'",
            "[ohpm",
            "ohpm = 1",
            "[ohpm]\nregistry = 42",
        ] {
            fs::write(&path, text).unwrap();
            assert!(location.registry().is_err(), "{text}");
            for value in [None, Some("https://new.example/")] {
                assert!(location.update(Key::OhpmRegistry, value).is_err(), "{text}");
                assert_eq!(fs::read_to_string(&path).unwrap(), text);
            }
        }
        let key = project_key(&root).unwrap();
        for text in [
            "overrides = 1".to_owned(),
            format!("[overrides]\n'{key}' = 1"),
        ] {
            fs::write(&path, &text).unwrap();
            let location = Location::new(Scope::UserProject, Some(&root), &path).unwrap();
            assert!(location.registry().is_err());
            assert!(
                location
                    .update(Key::OhpmRegistry, Some("https://new.example/"))
                    .is_err()
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
    }

    #[test]
    fn manifest_project_root_wins_over_an_ancestors_configuration_marker() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".hapx")).unwrap();
        fs::write(
            dir.path().join(".hapx/config.toml"),
            "toolchain = 'ancestor'",
        )
        .unwrap();
        let root = dir.path().join("nested");
        fs::create_dir_all(root.join("entry/src")).unwrap();
        fs::write(root.join("build-profile.json5"), "{ modules: [] }").unwrap();
        let user = dir.path().join("user.toml");
        let location = Location::new(Scope::UserProject, Some(&root), &user).unwrap();
        location
            .update(Key::OhpmRegistry, Some("https://nested.example/"))
            .unwrap();
        let value = read_config(&user).unwrap().unwrap();
        assert!(
            value["overrides"]
                .get(root.canonicalize().unwrap().to_str().unwrap())
                .is_some()
        );
        assert_eq!(project_key(&root.join("entry/src")), project_key(&root));
    }

    #[cfg(unix)]
    #[test]
    fn dangling_configuration_links_are_errors_for_get_resolution_and_edits() {
        let (dir, root) = fixture();
        fs::create_dir_all(root.join(".hapx")).unwrap();
        let path = root.join(".hapx/config.local.toml");
        std::os::unix::fs::symlink(dir.path().join("absent.toml"), &path).unwrap();
        let user = dir.path().join("user.toml");
        let location = Location::new(Scope::ProjectLocal, Some(&root), &user).unwrap();
        assert!(location.registry().is_err());
        assert!(effective_registry(Some(&root), &user).is_err());
        for value in [None, Some("https://new.example/")] {
            assert!(location.update(Key::OhpmRegistry, value).is_err());
            assert!(
                fs::symlink_metadata(&path)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }
    }

    #[test]
    fn project_overrides_are_isolated_and_higher_values_ignore_lower_invalid_values() {
        let (dir, root) = fixture();
        let other = dir.path().join("other");
        fs::create_dir_all(&other).unwrap();
        let user = dir.path().join("user.toml");
        let first = Location::new(Scope::UserProject, Some(&root), &user).unwrap();
        first
            .update(Key::OhpmRegistry, Some("https://first.example/"))
            .unwrap();
        assert!(effective_registry(Some(&other), &user).unwrap().is_none());
        let local = Location::new(Scope::ProjectLocal, Some(&root), &user).unwrap();
        local
            .update(Key::OhpmRegistry, Some("https://local.example/"))
            .unwrap();
        fs::write(&user, "broken = [").unwrap();
        assert_eq!(
            effective_registry(Some(&root), &user)
                .unwrap()
                .unwrap()
                .value,
            "https://local.example/"
        );
        local.update(Key::OhpmRegistry, None).unwrap();
        assert!(effective_registry(Some(&root), &user).is_err());
    }
}
