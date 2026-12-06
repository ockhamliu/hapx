//! OHPM registry configuration discovery and validation.
use std::path::Path;

use anyhow::Result;

pub(crate) fn validate_registry(value: &str) -> Result<String, String> {
    let url = url::Url::parse(value)
        .map_err(|_| "OHPM registry must be a nonempty HTTP or HTTPS URL".to_owned())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || value
            .split_once("://")
            .is_some_and(|(_, rest)| rest.starts_with('/'))
        || !value
            .get(..url.scheme().len() + 3)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(&format!("{}://", url.scheme())))
        || value.chars().any(char::is_whitespace)
    {
        return Err("OHPM registry must be a nonempty HTTP or HTTPS URL".to_owned());
    }
    Ok(value.to_owned())
}

pub(crate) fn resolve_registry(
    requested: Option<&str>,
    root: &Path,
    user_config: &Path,
) -> Result<Option<String>> {
    if let Some(value) = requested {
        return validate_registry(value)
            .map(Some)
            .map_err(anyhow::Error::msg);
    }
    Ok(crate::settings::effective_registry(Some(root), user_config)?.map(|setting| setting.value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn registry_layers_override_and_missing_fields_fall_through() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        fs::create_dir_all(root.join(".hapx")).unwrap();
        let user = dir.path().join("config.toml");
        let shared = root.join(".hapx/config.toml");
        let local = root.join(".hapx/config.local.toml");
        assert_eq!(resolve_registry(None, &root, &user).unwrap(), None);
        for (path, url) in [
            (&user, "https://user.example"),
            (&shared, "https://shared.example"),
            (&local, "http://localhost:8080/ohpm/"),
        ] {
            fs::write(path, format!("[ohpm]\nregistry = '{url}'\n")).unwrap();
            assert_eq!(
                resolve_registry(None, &root, &user).unwrap().as_deref(),
                Some(url)
            );
        }
        assert_eq!(
            resolve_registry(Some("https://cli.example"), &root, &user)
                .unwrap()
                .as_deref(),
            Some("https://cli.example")
        );
        fs::write(&local, "[ohpm]\n").unwrap();
        assert_eq!(
            resolve_registry(None, &root, &user).unwrap().as_deref(),
            Some("https://shared.example")
        );
        fs::write(&local, "[ohpm]\nregistry = 42\n").unwrap();
        assert!(
            resolve_registry(None, &root, &user)
                .unwrap_err()
                .to_string()
                .contains("ohpm.registry")
        );
        for invalid in ["ohpm = 'invalid'", "[ohpm]\nregistry = ''"] {
            fs::write(&local, invalid).unwrap();
            let error = resolve_registry(None, &root, &user).unwrap_err();
            assert!(error.to_string().contains("config.local.toml"));
            assert_eq!(fs::read_to_string(&local).unwrap(), invalid);
            assert!(resolve_registry(Some("https://cli.example"), &root, &user).is_ok());
        }
        assert!(resolve_registry(Some(""), &root, &user).is_err());
        fs::write(&local, "toolchain = 'example'").unwrap();
        assert_eq!(
            resolve_registry(None, &root, &user).unwrap().as_deref(),
            Some("https://shared.example")
        );
        fs::write(&local, "[ohpm\n").unwrap();
        assert!(resolve_registry(None, &root, &user).is_err());
    }

    #[test]
    fn rejects_empty_invalid_and_whitespace_registries() {
        assert!(validate_registry("HTTPS://registry.example/path").is_ok());
        for value in [
            "",
            "https://",
            "https:///path",
            "ftp://host",
            " https://host",
            "https://host\n",
        ] {
            assert!(validate_registry(value).is_err(), "{value:?}");
        }
    }
}
