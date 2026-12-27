use std::path::Path;

use anyhow::{Context as _, Result};

use crate::context::Context;
use crate::output;
use crate::toolchain::{
    HOME_CONFIG_SCHEMA_VERSION, Toolchain, ToolchainStore, project_key, validate_home_config_schema,
};

use super::{ProjectPath, SaveScope};

#[cfg(test)]
const HOME_CONFIG_SCHEMA: &str = include_str!("../../../schemas/config.schema.json");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SelectionSource {
    Argument,
    Environment,
    ProjectLocal,
    ProjectShared,
    Home,
    Default,
    Registered,
    Discovered,
    None,
}

impl SelectionSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Argument => "commandLine",
            Self::Environment => "environment",
            Self::ProjectLocal => "projectLocal",
            Self::ProjectShared => "projectShared",
            Self::Home => "userProject",
            Self::Default => "userDefault",
            Self::Registered => "onlyRegistered",
            Self::Discovered => "autoDiscovery",
            Self::None => "none",
        }
    }
}

pub(super) fn selection_source(
    context: &Context,
    store: &ToolchainStore,
) -> Result<SelectionSource> {
    if context.requested_toolchain.is_some() {
        Ok(SelectionSource::Argument)
    } else if std::env::var_os("HAPX_TOOLCHAIN").is_some() {
        Ok(SelectionSource::Environment)
    } else if let Some((source, _)) = crate::toolchain::project_selection_with_source(&context.cwd)?
    {
        Ok(match source {
            crate::toolchain::ProjectSelectionSource::Local => SelectionSource::ProjectLocal,
            crate::toolchain::ProjectSelectionSource::Shared => SelectionSource::ProjectShared,
        })
    } else if crate::toolchain::home_selection(&context.cwd)?.is_some() {
        Ok(SelectionSource::Home)
    } else if store.default_name()?.is_some() {
        Ok(SelectionSource::Default)
    } else if store.list()?.len() == 1 {
        Ok(SelectionSource::Registered)
    } else if crate::toolchain::automatic_toolchain().is_some() {
        Ok(SelectionSource::Discovered)
    } else {
        Ok(SelectionSource::None)
    }
}

pub(super) const CURRENT_FIELDS: &[output::Field] = &[
    output::field("name", "string", "Toolchain name"),
    output::field(
        "path",
        "string",
        "Toolchain directory (hapx-managed when registered)",
    ),
    output::field(
        "selectedBy",
        "string",
        "Scope or input that selected the effective toolchain",
    ),
    output::field(
        "configuredSelections",
        "object",
        "Selections configured for each project or user scope",
    ),
];

pub(super) fn current_json(
    toolchain: &Toolchain,
    source: SelectionSource,
    default: Option<String>,
    home: Option<String>,
    local: Option<String>,
    config: Option<String>,
) -> serde_json::Value {
    serde_json::json!({
        "name": toolchain.name,
        "path": toolchain.registration_root(),
        "selectedBy": source.as_str(),
        "configuredSelections": {
            "userDefault": default,
            "userProject": home,
            "projectLocal": local,
            "projectShared": config,
        },
    })
}

pub(super) fn render_current(toolchain: &Toolchain) -> String {
    format!("{}\n", toolchain.name)
}

pub(super) fn save_selection(
    context: &Context,
    scope: SaveScope,
    name: Option<&str>,
) -> Result<()> {
    let project = ProjectPath::find(&context.cwd)?;
    match scope {
        SaveScope::ProjectShared => {
            save_project_selection(&project.join(".hapx/config.toml"), name)
        }
        SaveScope::ProjectLocal => {
            save_project_selection(&project.join(".hapx/config.local.toml"), name)
        }
        SaveScope::UserProject => {
            let key = project_key(&project).context("cannot determine the project path")?;
            let path = crate::paths::discover()?.config_file();
            save_home_selection(&path, &key, name)
        }
    }
}

pub(super) fn effective_save_scope(scope: Option<SaveScope>) -> SaveScope {
    scope.unwrap_or(SaveScope::UserProject)
}

fn save_project_selection(path: &Path, name: Option<&str>) -> Result<()> {
    crate::config_store::with_lock(path, || {
        let mut value = read_config_or_empty(path)?;
        update_selection(&mut value, "toolchain", name)?;
        write_toml(path, &value)
    })
}

fn save_home_selection(path: &Path, key: &str, name: Option<&str>) -> Result<()> {
    crate::config_store::with_lock(path, || {
        let mut value = read_config_or_empty(path)?;
        update_home_override(&mut value, key, name)?;
        write_home_toml(path, &mut value)
    })
}

/// The only case that may use the empty-configuration semantics: the file is absent.
///
/// A file that exists but cannot be read or parsed is an error, so a save fails
/// before touching it instead of replacing it with just the new selection.
fn read_config_or_empty(path: &Path) -> Result<toml::Value> {
    Ok(crate::toolchain::read_config(path)?
        .unwrap_or_else(|| toml::Value::Table(Default::default())))
}

pub(super) fn project_layer_selection(project: &Path, file_name: &str) -> Result<Option<String>> {
    let path = project.join(".hapx").join(file_name);
    let Some(value) = crate::toolchain::read_config(&path)? else {
        return Ok(None);
    };
    crate::toolchain::toolchain_selection(&path, &value)
}

fn update_selection(value: &mut toml::Value, key: &str, name: Option<&str>) -> Result<()> {
    let table = value
        .as_table_mut()
        .context("configuration must be a TOML table")?;
    if let Some(name) = name {
        table.insert(key.to_owned(), toml::Value::String(name.to_owned()));
    } else {
        table.remove(key);
    }
    Ok(())
}

fn update_home_override(value: &mut toml::Value, key: &str, name: Option<&str>) -> Result<()> {
    let root = value
        .as_table_mut()
        .context("home override configuration must be a TOML table")?;
    let overrides = root
        .entry("overrides")
        .or_insert_with(|| toml::Value::Table(Default::default()))
        .as_table_mut()
        .context("home override records must be a TOML table")?;
    if let Some(name) = name {
        let record = overrides
            .entry(key.to_owned())
            .or_insert_with(|| toml::Value::Table(Default::default()))
            .as_table_mut()
            .context("home override record must be a TOML table")?;
        record.insert("toolchain".to_owned(), toml::Value::String(name.to_owned()));
    } else if let Some(record) = overrides.get_mut(key) {
        let record = record
            .as_table_mut()
            .context("home override record must be a TOML table")?;
        record.remove("toolchain");
        if record.is_empty() {
            overrides.remove(key);
        }
    }
    let empty = overrides.is_empty();
    if empty {
        root.remove("overrides");
    }
    Ok(())
}

fn write_toml(path: &Path, value: &toml::Value) -> Result<()> {
    crate::config_store::save(path, value, false)
}

fn write_home_toml(path: &Path, value: &mut toml::Value) -> Result<()> {
    let table = value
        .as_table_mut()
        .context("user configuration must be a TOML table")?;
    if !table.contains_key("schema_version") {
        table.insert(
            "schema_version".to_owned(),
            toml::Value::Integer(HOME_CONFIG_SCHEMA_VERSION),
        );
    }
    validate_home_config_schema(path, value)?;

    crate::config_store::save(path, value, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::Context;
    use std::{fs, path::PathBuf};

    /// Read a written configuration back as the production reader sees it.
    fn stored(path: &Path) -> toml::Value {
        crate::toolchain::read_config(path)
            .unwrap()
            .unwrap_or_else(|| toml::Value::Table(Default::default()))
    }

    #[test]
    fn selection_sources_use_the_public_scope_vocabulary() {
        for (source, expected) in [
            (SelectionSource::Argument, "commandLine"),
            (SelectionSource::Environment, "environment"),
            (SelectionSource::ProjectLocal, "projectLocal"),
            (SelectionSource::ProjectShared, "projectShared"),
            (SelectionSource::Home, "userProject"),
            (SelectionSource::Default, "userDefault"),
            (SelectionSource::Registered, "onlyRegistered"),
            (SelectionSource::Discovered, "autoDiscovery"),
            (SelectionSource::None, "none"),
        ] {
            assert_eq!(source.as_str(), expected);
        }
    }

    #[test]
    fn current_toolchain_renders_only_its_name() {
        let toolchain = Toolchain {
            kind: "ide".into(),
            main: "26.0.0.621".into(),
            name: "api-26.0.0.32-ide-26.0.0.621".into(),
            root: PathBuf::from("/Applications/DevEco Studio.app/Contents"),
            sdk: "26.0.0.32".into(),
            status: "ok".into(),
        };
        let rendered = render_current(&toolchain);

        assert_eq!(rendered, "api-26.0.0.32-ide-26.0.0.621\n");
    }

    #[test]
    fn current_toolchain_json_uses_explicit_scope_names_and_path() {
        let toolchain = Toolchain {
            kind: "ide".into(),
            main: "26.0.0.621".into(),
            name: "api-26.0.0.32-ide-26.0.0.621".into(),
            root: PathBuf::from("/managed/toolchains/api-26.0.0.32-ide-26.0.0.621/ide"),
            sdk: "26.0.0.32".into(),
            status: "ok".into(),
        };

        let value = current_json(
            &toolchain,
            SelectionSource::Registered,
            None,
            None,
            None,
            Some("api-26.0.0.32-ide-26.0.0.621".into()),
        );

        assert_eq!(
            value.get("path").and_then(serde_json::Value::as_str),
            Some("/managed/toolchains/api-26.0.0.32-ide-26.0.0.621")
        );
        assert_eq!(value["selectedBy"], "onlyRegistered");
        assert!(value.get("root").is_none());
        assert!(value.get("source").is_none());
        assert!(value.get("layers").is_none());
        assert!(value.get("baseline").is_none());
        assert!(value.get("homeOverrides").is_none());
        assert!(value.get("notes").is_none());
        assert_eq!(
            value
                .pointer("/configuredSelections/projectShared")
                .and_then(serde_json::Value::as_str),
            Some("api-26.0.0.32-ide-26.0.0.621")
        );
        assert!(value.pointer("/configuredSelections/shared").is_none());
    }

    #[test]
    fn save_selection_writes_and_clears_project_layers() {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path();
        fs::create_dir_all(project.join("hvigor")).unwrap();
        fs::write(project.join("hvigor/hvigor-config.json5"), "{}").unwrap();
        fs::write(project.join("build-profile.json5"), "{ modules: [] }").unwrap();
        fs::create_dir_all(project.join(".hapx")).unwrap();
        fs::write(project.join(".hapx/config.toml"), "existing = 'value'\n").unwrap();
        let context = Context {
            verbose: false,
            quiet: false,
            requested_toolchain: None,
            cwd: project.to_path_buf(),
            proxy: Default::default(),
            http: Default::default(),
            language_mode: None,
        };

        save_selection(&context, SaveScope::ProjectShared, Some("api-6.0")).unwrap();
        let config = stored(&project.join(".hapx/config.toml"));
        assert_eq!(
            config.get("existing").and_then(toml::Value::as_str),
            Some("value")
        );
        assert_eq!(
            config.get("toolchain").and_then(toml::Value::as_str),
            Some("api-6.0")
        );

        save_selection(&context, SaveScope::ProjectLocal, Some("api-6.1")).unwrap();
        let local = stored(&project.join(".hapx/config.local.toml"));
        assert_eq!(
            local.get("toolchain").and_then(toml::Value::as_str),
            Some("api-6.1")
        );

        save_selection(&context, SaveScope::ProjectShared, None).unwrap();
        let config = stored(&project.join(".hapx/config.toml"));
        assert!(config.get("toolchain").is_none());
    }

    #[test]
    fn home_override_updates_and_clears_without_touching_other_config() {
        let mut value = "other = 'value'".parse::<toml::Value>().unwrap();
        update_home_override(&mut value, "/project", Some("api-6.0")).unwrap();
        assert_eq!(
            value
                .get("overrides")
                .and_then(|value| value.get("/project"))
                .and_then(|value| value.get("toolchain"))
                .and_then(toml::Value::as_str),
            Some("api-6.0")
        );
        update_home_override(&mut value, "/project", None).unwrap();
        assert!(value.get("overrides").is_none());
        assert_eq!(
            value.get("other").and_then(toml::Value::as_str),
            Some("value")
        );
    }

    #[test]
    fn missing_save_scope_defaults_to_home() {
        assert_eq!(effective_save_scope(None), SaveScope::UserProject);
        assert_eq!(
            effective_save_scope(Some(SaveScope::ProjectLocal)),
            SaveScope::ProjectLocal
        );
    }

    #[test]
    fn home_config_declares_schema_and_version() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        let mut value = "[overrides.'/project']\ntoolchain = 'api-6.0'"
            .parse::<toml::Value>()
            .unwrap();

        let schema: serde_json::Value = serde_json::from_str(HOME_CONFIG_SCHEMA).unwrap();
        assert_eq!(
            schema.get("$schema").and_then(serde_json::Value::as_str),
            Some("https://json-schema.org/draft/2020-12/schema")
        );

        write_home_toml(&path, &mut value).unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("#:schema ./config.schema.json\n"));
        let parsed = text.parse::<toml::Value>().unwrap();
        assert_eq!(
            parsed
                .get("schema_version")
                .and_then(toml::Value::as_integer),
            Some(HOME_CONFIG_SCHEMA_VERSION)
        );
        assert!(parsed.get("default").is_none());
        assert_eq!(
            parsed
                .get("overrides")
                .and_then(|value| value.get("/project"))
                .and_then(|value| value.get("toolchain"))
                .and_then(toml::Value::as_str),
            Some("api-6.0")
        );
        assert_eq!(
            fs::read_to_string(directory.path().join("config.schema.json")).unwrap(),
            HOME_CONFIG_SCHEMA
        );
    }

    #[test]
    fn home_config_rejects_unknown_schema_version() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        let mut value = "schema_version = 2".parse::<toml::Value>().unwrap();

        let error = write_home_toml(&path, &mut value).unwrap_err();

        assert!(error.to_string().contains("schema version"));
        assert!(!path.exists());
    }

    #[test]
    fn malformed_configuration_shapes_return_specific_errors() {
        let mut scalar = toml::Value::String("invalid".to_owned());
        assert!(
            update_selection(&mut scalar, "toolchain", Some("api-6"))
                .unwrap_err()
                .to_string()
                .contains("must be a TOML table")
        );
        assert!(
            update_home_override(&mut scalar, "/project", Some("api-6"))
                .unwrap_err()
                .to_string()
                .contains("home override configuration")
        );

        let mut invalid_overrides = "overrides = 'invalid'".parse::<toml::Value>().unwrap();
        assert!(
            update_home_override(&mut invalid_overrides, "/project", Some("api-6"))
                .unwrap_err()
                .to_string()
                .contains("home override records")
        );
    }

    #[test]
    fn invalid_project_configuration_is_rejected_without_erasing_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(".hapx/config.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = "important = 'keep'\ntoolchain = [invalid\n";
        fs::write(&path, original).unwrap();

        let result = save_project_selection(&path, Some("replacement"));
        let bytes = fs::read(&path).unwrap();

        assert!(
            result.is_err(),
            "invalid config accepted; resulting bytes: {:?}",
            String::from_utf8_lossy(&bytes)
        );
        assert_eq!(
            bytes,
            original.as_bytes(),
            "the original bytes must be preserved"
        );
        let error = result.unwrap_err().to_string();
        assert!(error.contains("config.toml"), "{error}");
        assert!(error.contains("cannot parse"), "{error}");
    }

    #[test]
    fn missing_configuration_is_empty_but_invalid_toml_is_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing.toml");
        let invalid = directory.path().join("invalid.toml");
        let original = "important = 'keep'\ntoolchain = [invalid\n";
        fs::write(&invalid, original).unwrap();

        assert!(
            crate::toolchain::read_config(&missing).unwrap().is_none(),
            "a missing file is the only empty-configuration case"
        );
        let error = crate::toolchain::read_config(&invalid)
            .unwrap_err()
            .to_string();
        assert!(error.contains("invalid.toml"), "{error}");
        assert!(error.contains("cannot parse"), "{error}");
        assert_eq!(
            fs::read_to_string(&invalid).unwrap(),
            original,
            "reading a broken configuration must not rewrite it"
        );
    }

    #[test]
    fn unreadable_configuration_is_an_error_rather_than_empty_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        // Invalid UTF-8 is the platform-independent unreadable boundary: the bytes
        // exist but cannot be decoded into a document.
        fs::write(&path, [0xff, 0xfe]).unwrap();

        let error = save_project_selection(&path, Some("replacement"))
            .unwrap_err()
            .to_string();

        assert!(error.contains("cannot read"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), [0xff, 0xfe]);
    }

    #[test]
    fn invalid_home_configuration_is_rejected_without_erasing_other_overrides() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        let original = "schema_version = 1\n\n[overrides.'/project']\ntoolchain = [invalid\n\n[overrides.'/other']\ntoolchain = 'other-toolchain'\n";
        fs::write(&path, original).unwrap();

        let error = save_home_selection(&path, "/project", Some("replacement"))
            .unwrap_err()
            .to_string();

        assert!(error.contains("cannot parse"), "{error}");
        assert_eq!(
            fs::read(&path).unwrap(),
            original.as_bytes(),
            "a rejected save must leave every byte and every other override intact"
        );
    }

    #[test]
    fn toolchain_and_registry_edits_preserve_each_other_and_comments() {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("project");
        fs::create_dir_all(project.join("hvigor")).unwrap();
        fs::write(project.join("hvigor/hvigor-config.json5"), "{}").unwrap();
        let path = directory.path().join("config.toml");
        let key = project_key(&project).unwrap();
        let location = crate::settings::Location::new(
            crate::settings::Scope::UserProject,
            Some(&project),
            &path,
        )
        .unwrap();
        location
            .update(
                crate::settings::Key::OhpmRegistry,
                Some("https://registry.example/"),
            )
            .unwrap();
        let original = fs::read_to_string(&path).unwrap();
        fs::write(&path, format!("# preserve this comment\n{original}")).unwrap();
        save_home_selection(&path, &key, Some("first")).unwrap();
        save_home_selection(&path, &key, Some("second")).unwrap();
        assert_eq!(
            location.registry().unwrap().as_deref(),
            Some("https://registry.example/")
        );
        save_home_selection(&path, &key, None).unwrap();
        assert_eq!(
            location.registry().unwrap().as_deref(),
            Some("https://registry.example/")
        );
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("# preserve this comment")
        );
        save_home_selection(&path, &key, Some("third")).unwrap();
        location
            .update(crate::settings::Key::OhpmRegistry, None)
            .unwrap();
        assert_eq!(
            crate::toolchain::home_selection_at(&path, &key)
                .unwrap()
                .as_deref(),
            Some("third")
        );
        save_home_selection(&path, &key, None).unwrap();
        assert!(stored(&path).get("overrides").is_none());
    }

    #[test]
    fn home_save_preserves_other_fields_and_other_project_overrides() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        fs::write(
            &path,
            "schema_version = 1\nnote = 'keep'\n\n[overrides.'/other']\ntoolchain = 'other-toolchain'\n",
        )
        .unwrap();

        save_home_selection(&path, "/project", Some("api-6.0")).unwrap();

        let value = stored(&path);
        assert_eq!(
            value.get("note").and_then(toml::Value::as_str),
            Some("keep"),
            "unrelated fields survive a legitimate save"
        );
        let overrides = value
            .get("overrides")
            .and_then(toml::Value::as_table)
            .unwrap();
        assert_eq!(
            overrides
                .get("/other")
                .and_then(|record| record.get("toolchain"))
                .and_then(toml::Value::as_str),
            Some("other-toolchain"),
            "another project's override survives"
        );
        assert_eq!(
            overrides
                .get("/project")
                .and_then(|record| record.get("toolchain"))
                .and_then(toml::Value::as_str),
            Some("api-6.0")
        );

        save_home_selection(&path, "/project", None).unwrap();
        let value = stored(&path);
        let overrides = value
            .get("overrides")
            .and_then(toml::Value::as_table)
            .unwrap();
        assert!(overrides.get("/project").is_none());
        assert!(
            overrides.get("/other").is_some(),
            "clearing one selection keeps the other project's override"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_write_leaves_the_original_bytes_and_no_temporary_file() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        let original = "important = 'keep'\ntoolchain = 'old'\n";
        fs::write(&path, original).unwrap();

        // A read-only directory lets the read succeed and the sibling temporary
        // file creation fail, which is the write-failure boundary without a
        // platform-specific injection point.
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o555)).unwrap();
        let writable = fs::write(directory.path().join(".write-probe"), b"").is_ok();
        let result = if writable {
            // The fixture cannot create a failing write here (for example as
            // root); restore and skip rather than asserting a false negative.
            fs::remove_file(directory.path().join(".write-probe")).unwrap();
            None
        } else {
            Some(save_project_selection(&path, Some("replacement")))
        };
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755)).unwrap();

        let Some(result) = result else {
            return;
        };
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("cannot create a configuration lock")
                || error.contains("cannot create a temporary configuration"),
            "{error}"
        );
        assert_eq!(
            fs::read(&path).unwrap(),
            original.as_bytes(),
            "a failed save must not truncate or replace the original"
        );
        let leftovers = fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != "config.toml")
            .collect::<Vec<_>>();
        assert!(
            leftovers.is_empty(),
            "a failed save must clean up its temporary file: {leftovers:?}"
        );
    }

    #[test]
    fn project_layer_selection_distinguishes_missing_valid_and_broken_values() {
        let directory = tempfile::tempdir().unwrap();
        let hapx = directory.path().join(".hapx");
        fs::create_dir_all(&hapx).unwrap();

        assert_eq!(
            project_layer_selection(directory.path(), "config.toml").unwrap(),
            None
        );
        fs::write(hapx.join("config.toml"), "toolchain = 'api-6'\n").unwrap();
        assert_eq!(
            project_layer_selection(directory.path(), "config.toml")
                .unwrap()
                .as_deref(),
            Some("api-6")
        );
        fs::write(hapx.join("config.toml"), "other = 'value'\n").unwrap();
        assert_eq!(
            project_layer_selection(directory.path(), "config.toml").unwrap(),
            None,
            "a valid layer without the field selects nothing"
        );
        fs::write(hapx.join("config.toml"), "toolchain = 6\n").unwrap();
        let error = project_layer_selection(directory.path(), "config.toml")
            .unwrap_err()
            .to_string();
        assert!(error.contains("must be a string"), "{error}");
        fs::write(hapx.join("config.toml"), "toolchain = [invalid\n").unwrap();
        let error = project_layer_selection(directory.path(), "config.toml")
            .unwrap_err()
            .to_string();
        assert!(error.contains("cannot parse"), "{error}");
    }

    #[test]
    fn existing_supported_schema_is_reused_but_non_integer_schema_is_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let supported = directory.path().join("supported/config.toml");
        let mut value = format!("schema_version = {HOME_CONFIG_SCHEMA_VERSION}")
            .parse::<toml::Value>()
            .unwrap();
        write_home_toml(&supported, &mut value).unwrap();
        assert!(supported.exists());

        let invalid = directory.path().join("invalid/config.toml");
        let mut value = "schema_version = 'one'".parse::<toml::Value>().unwrap();
        assert!(write_home_toml(&invalid, &mut value).is_err());
        assert!(!invalid.exists());
    }
}
