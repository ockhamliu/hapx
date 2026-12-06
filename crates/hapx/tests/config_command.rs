//! Configuration commands run against isolated projects and user homes.
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct Fixture {
    _dir: tempfile::TempDir,
    home: PathBuf,
    project: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        fs::create_dir_all(project.join("entry/src/main")).unwrap();
        fs::create_dir_all(project.join("hvigor")).unwrap();
        fs::write(
            project.join("build-profile.json5"),
            "{ modules: [{ name: 'entry', srcPath: './entry' }] }",
        )
        .unwrap();
        fs::write(project.join("hvigor/hvigor-config.json5"), "{}").unwrap();
        Self {
            home: dir.path().join("home"),
            _dir: dir,
            project,
        }
    }
    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hapx"));
        command
            .args(args)
            .current_dir(cwd)
            .env("HAPX_HOME", &self.home);
        for variable in [
            "HAPX_CONFIG_DIR",
            "HAPX_DATA_DIR",
            "HAPX_STATE_DIR",
            "HAPX_CACHE_DIR",
            "HAPX_RUNTIME_DIR",
            "HAPX_TOOLCHAIN",
        ] {
            command.env_remove(variable);
        }
        command.output().unwrap()
    }
    fn success(&self, cwd: &Path, args: &[&str]) -> String {
        let output = self.run(cwd, args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }
    fn user_config(&self) -> PathBuf {
        self.home.join("config/config.toml")
    }
}

#[test]
fn scoped_settings_round_trip_and_effective_get_reports_the_source() {
    let f = Fixture::new();
    let nested = f.project.join("entry/src/main");
    assert_eq!(
        f.success(&nested, &["config", "get", "ohpm.registry"]),
        "not configured\n"
    );
    let scopes = [
        "user-default",
        "user-project",
        "project-shared",
        "project-local",
    ];
    for (index, scope) in scopes.into_iter().enumerate() {
        let url = format!("https://layer{index}.example/ohpm/");
        f.success(
            &nested,
            &["config", "set", "ohpm.registry", &url, "--scope", scope],
        );
        let output = f.success(&nested, &["config", "get", "ohpm.registry"]);
        assert!(
            output.starts_with(&format!("{url}\nsource: {scope} (")),
            "{output}"
        );
        assert!(
            f.success(
                &nested,
                &["config", "get", "ohpm.registry", "--scope", scope]
            )
            .contains(&url)
        );
    }
    let user_before = fs::read_to_string(f.user_config()).unwrap();
    f.success(
        &nested,
        &[
            "config",
            "set",
            "ohpm.registry",
            "https://default-scope.example/",
        ],
    );
    let saved: toml::Value = fs::read_to_string(f.user_config())
        .unwrap()
        .parse()
        .unwrap();
    let root = f
        .project
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        saved["overrides"][&root]["ohpm"]["registry"].as_str(),
        Some("https://default-scope.example/")
    );
    assert_ne!(fs::read_to_string(f.user_config()).unwrap(), user_before);
    for scope in scopes.into_iter().rev() {
        f.success(
            &nested,
            &["config", "unset", "ohpm.registry", "--scope", scope],
        );
        f.success(
            &nested,
            &["config", "unset", "ohpm.registry", "--scope", scope],
        );
    }
    assert_eq!(
        f.success(&nested, &["config", "get", "ohpm.registry"]),
        "not configured\n"
    );
    assert!(
        f.success(&nested, &["config", "path"])
            .contains("config.toml")
    );
}

#[test]
fn user_default_works_outside_projects_and_project_scopes_fail() {
    let f = Fixture::new();
    let outside = f._dir.path();
    f.success(
        outside,
        &[
            "config",
            "unset",
            "ohpm.registry",
            "--scope",
            "user-default",
        ],
    );
    assert!(!f.home.exists());
    f.success(
        outside,
        &[
            "config",
            "set",
            "ohpm.registry",
            "https://default.example/",
            "--scope",
            "user-default",
        ],
    );
    assert!(
        f.success(outside, &["config", "get", "ohpm.registry"])
            .contains("source: user-default")
    );
    for args in [
        vec!["config", "set", "ohpm.registry", "https://project.example/"],
        vec!["config", "get", "ohpm.registry", "--scope", "user-project"],
        vec![
            "config",
            "unset",
            "ohpm.registry",
            "--scope",
            "project-local",
        ],
    ] {
        assert!(!f.run(outside, &args).status.success());
    }
}

#[test]
fn invalid_inputs_leave_existing_configuration_untouched_and_aliases_match_toolchain() {
    let f = Fixture::new();
    for (alias, canonical) in [
        ("home", "user-project"),
        ("config", "project-shared"),
        ("local-config", "project-local"),
    ] {
        f.success(
            &f.project,
            &[
                "config",
                "set",
                "ohpm.registry",
                "https://alias.example/",
                "--scope",
                alias,
            ],
        );
        assert!(
            f.success(
                &f.project,
                &["config", "get", "ohpm.registry", "--scope", canonical]
            )
            .contains("https://alias.example/")
        );
    }
    let path = f.user_config();
    let before = fs::read(&path).unwrap();
    for args in [
        vec!["config", "set", "unknown.key", "value"],
        vec!["config", "set", "ohpm.registry", "https://"],
        vec![
            "config",
            "set",
            "ohpm.registry",
            "https://valid.example/",
            "--scope",
            "invalid",
        ],
    ] {
        assert!(!f.run(&f.project, &args).status.success());
        assert_eq!(fs::read(&path).unwrap(), before);
    }
    fs::write(&path, "schema_version = 2\n").unwrap();
    assert!(
        !f.run(
            &f.project,
            &["config", "set", "ohpm.registry", "https://new.example/"]
        )
        .status
        .success()
    );
    assert_eq!(fs::read_to_string(path).unwrap(), "schema_version = 2\n");
}

#[cfg(unix)]
#[test]
fn project_symlinks_and_module_directories_share_the_same_user_override() {
    let f = Fixture::new();
    let link = f._dir.path().join("alias");
    std::os::unix::fs::symlink(&f.project, &link).unwrap();
    f.success(
        &link.join("entry/src/main"),
        &[
            "config",
            "set",
            "ohpm.registry",
            "https://canonical.example/",
        ],
    );
    assert!(
        f.success(&f.project, &["config", "get", "ohpm.registry"])
            .contains("https://canonical.example/")
    );
    let value: toml::Value = fs::read_to_string(f.user_config())
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(value["overrides"].as_table().unwrap().len(), 1);
    assert!(
        value["overrides"]
            .get(f.project.canonicalize().unwrap().to_str().unwrap())
            .is_some()
    );
}

#[test]
fn effective_get_reports_malformed_projects_instead_of_falling_back_to_global() {
    let f = Fixture::new();
    f.success(
        f._dir.path(),
        &[
            "config",
            "set",
            "ohpm.registry",
            "https://global.example/",
            "--scope",
            "user-default",
        ],
    );
    fs::write(f.project.join("build-profile.json5"), "{ modules: [invalid").unwrap();
    assert!(
        !f.run(&f.project, &["config", "get", "ohpm.registry"])
            .status
            .success()
    );
    assert!(
        f.success(
            &f.project,
            &["config", "get", "ohpm.registry", "--scope", "user-default"]
        )
        .contains("https://global.example/")
    );
}
