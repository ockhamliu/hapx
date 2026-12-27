use std::{ffi::OsStr, fs, path::PathBuf};

use anyhow::{Context as _, Result, bail};
use clap::Args;
use clap_complete::{ArgValueCompleter, CompletionCandidate};

use crate::{
    assets::{project_template, write_embedded_dir},
    completion::option as completion_option,
    context::Context,
    output::{self, Status},
    templates::ProjectTemplate,
    toolchain::{HarmonyApiLevel, ToolchainStore},
};

pub fn handle(args: NewArgs, context: &Context) -> Result<()> {
    let toolchain = context.toolchain()?;
    create_project(
        args,
        context,
        &toolchain.harmony_api_levels()?,
        toolchain.default_harmony_api_level()?,
        &toolchain.model_version()?,
    )
}

fn create_project(
    args: NewArgs,
    context: &Context,
    api_levels: &[HarmonyApiLevel],
    default_api_level: u32,
    model_version: &str,
) -> Result<()> {
    let app_name = args.app_name;
    let bundle = match args.bundle_name {
        Some(bundle_name) => bundle_name,
        None => {
            let suffix = sanitize(&app_name);
            if suffix.is_empty() {
                bail!(
                    "cannot derive a bundle name from {app_name:?}; pass --bundle-name explicitly"
                );
            }
            format!("com.example.{suffix}")
        }
    };
    let requested_root = args
        .project_path
        .unwrap_or_else(|| PathBuf::from(&app_name));
    let root = if requested_root.is_absolute() {
        requested_root
    } else {
        context.cwd.join(requested_root)
    };
    let api_level = args.api_level.unwrap_or(default_api_level);
    let api_version = api_levels
        .iter()
        .find(|api| api.level == api_level)
        .with_context(|| {
            let available = api_levels
                .iter()
                .map(|api| api.level.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "API level {api_level} is not supported by the current toolchain; available values: {available}"
            )
        })?
        .version
        .clone();
    if root.exists() && fs::read_dir(&root)?.next().is_some() {
        bail!("destination {} is not empty", root.display());
    }

    let values = args.template.values(api_level);
    let api_level = api_level.to_string();
    let app_name_json = serde_json::to_string(&app_name)?;
    write_embedded_dir(
        project_template(args.template.name())?,
        &root,
        &[
            ("{{app_name_json}}", &app_name_json),
            ("{{bundle_name}}", &bundle),
            ("{{api_version}}", &api_version),
            ("{{model_version}}", model_version),
            ("{{use_normalized_ohm_url}}", values.use_normalized_ohm_url),
            (
                "{{release_build_option_set}}",
                values.release_build_option_set,
            ),
        ],
    )?;

    output::status(
        context,
        Status::Created,
        format_args!("project {}", root.display()),
    );
    output::detail(context, format_args!("template: {}", args.template.name()));
    output::detail(context, format_args!("app: {app_name}"));
    output::detail(context, format_args!("bundle: {bundle}"));
    output::detail(context, format_args!("API level: {api_level}"));
    Ok(())
}

fn complete_api_levels(current: &OsStr) -> Vec<CompletionCandidate> {
    let base = std::env::current_dir().unwrap_or_default();
    let cwd = completion_option("--directory", Some("-C"))
        .map(PathBuf::from)
        .map(|path| {
            if path.is_absolute() {
                path
            } else {
                base.join(path)
            }
        })
        .unwrap_or(base);
    let requested = completion_option("--toolchain", None);
    let result = ToolchainStore::open().and_then(|store| {
        let toolchain = store.resolve(requested.as_deref(), &cwd)?;
        let default = toolchain.default_harmony_api_level()?;
        Ok(api_level_candidates(
            current,
            toolchain.harmony_api_levels()?,
            default,
        ))
    });
    result.unwrap_or_default()
}

fn api_level_candidates(
    current: &OsStr,
    mut levels: Vec<HarmonyApiLevel>,
    default: u32,
) -> Vec<CompletionCandidate> {
    let current = current.to_string_lossy();
    levels.sort_by_key(|api| (api.level != default, api.level));
    levels
        .into_iter()
        .filter(|api| api.level.to_string().starts_with(current.as_ref()))
        .map(|api| {
            let suffix = if api.level == default {
                ", default"
            } else {
                ""
            };
            CompletionCandidate::new(api.level.to_string())
                .help(Some(format!("HarmonyOS {}{suffix}", api.version).into()))
        })
        .collect()
}

fn parse_app_name(value: &str) -> std::result::Result<String, String> {
    if value.trim().is_empty() {
        return Err("app name must not be empty".to_owned());
    }
    Ok(value.to_owned())
}

fn sanitize(value: &str) -> String {
    value
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || *character == '_')
        .flat_map(char::to_lowercase)
        .collect()
}

#[derive(Args, Debug)]
pub struct NewArgs {
    /// Directory to create; defaults to the application name
    #[arg(long, value_hint = clap::ValueHint::DirPath)]
    pub project_path: Option<PathBuf>,
    /// User-visible application name
    #[arg(long, required = true, value_parser = parse_app_name)]
    pub app_name: String,
    /// HarmonyOS bundle name; defaults to com.example.<sanitized-app-name>
    #[arg(long)]
    pub bundle_name: Option<String>,
    /// Target and compatible HarmonyOS API level
    #[arg(long, add = ArgValueCompleter::new(complete_api_levels))]
    pub api_level: Option<u32>,
    /// Bundled project template
    #[arg(long, value_enum, default_value = "application-arkts")]
    pub template: ProjectTemplate,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handle(args: NewArgs, context: &Context) -> Result<()> {
        create_project(
            args,
            context,
            &[
                HarmonyApiLevel {
                    level: 20,
                    version: "6.0.0(20)".to_owned(),
                },
                HarmonyApiLevel {
                    level: 26,
                    version: "26.0.0".to_owned(),
                },
            ],
            26,
            "26.0.0",
        )
    }

    fn handle_with_levels(
        args: NewArgs,
        context: &Context,
        levels: &[HarmonyApiLevel],
        default_api_level: u32,
    ) -> Result<()> {
        create_project(args, context, levels, default_api_level, "26.0.0")
    }

    /// API levels used by the committed template contract, oldest first.
    fn contract_levels() -> Vec<HarmonyApiLevel> {
        [
            (10, "4.0.0(10)"),
            (11, "4.1.0(11)"),
            (12, "5.0.0(12)"),
            (20, "6.0.0(20)"),
            (26, "26.0.0"),
        ]
        .into_iter()
        .map(|(level, version)| HarmonyApiLevel {
            level,
            version: version.to_owned(),
        })
        .collect()
    }

    /// Generate one project at `api_level` and return its temporary owner and root.
    fn generate(
        template: ProjectTemplate,
        api_level: Option<u32>,
        levels: &[HarmonyApiLevel],
    ) -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("project");
        handle_with_levels(
            NewArgs {
                project_path: Some(root.clone()),
                app_name: "Parity".to_owned(),
                bundle_name: Some("com.example.parity".to_owned()),
                api_level,
                template,
            },
            &context(directory.path()),
            levels,
            26,
        )
        .unwrap();
        (directory, root)
    }

    /// One committed expected template document, parsed as JSON5.
    fn contract_fixture(name: &str) -> serde_json::Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/template-contract")
            .join(name);
        crate::project::read_json5(&path)
            .unwrap_or_else(|error| panic!("cannot read fixture {}: {error:#}", path.display()))
    }

    fn product_build_option(root: &std::path::Path) -> serde_json::Value {
        crate::project::read_json5(&root.join("build-profile.json5"))
            .unwrap()
            .pointer("/app/products/0/buildOption")
            .cloned()
            .expect("the generated product declares buildOption")
    }

    fn context(cwd: &std::path::Path) -> Context {
        Context {
            verbose: false,
            quiet: true,
            requested_toolchain: None,
            cwd: cwd.to_path_buf(),
            proxy: Default::default(),
            http: Default::default(),
            language_mode: None,
        }
    }

    #[test]
    fn sanitizes_default_bundle_names_to_ascii_identifiers() {
        assert_eq!(sanitize("My Demo_App-2!"), "mydemo_app2");
        assert_eq!(sanitize("Already_clean"), "already_clean");
    }

    #[test]
    fn rejects_default_bundle_names_for_apps_without_ascii_identifiers() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("symbols");

        let error = handle(
            NewArgs {
                project_path: Some(root.clone()),
                app_name: "示例应用".to_owned(),
                bundle_name: None,
                api_level: None,
                template: ProjectTemplate::Arkts,
            },
            &context(directory.path()),
        )
        .unwrap_err();

        assert!(error.to_string().contains("--bundle-name"));
        assert!(!root.exists());
    }

    #[test]
    fn accepts_explicit_bundle_names_for_apps_without_ascii_identifiers() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("chinese");

        handle(
            NewArgs {
                project_path: Some(root.clone()),
                app_name: "示例应用".to_owned(),
                bundle_name: Some("com.example.demo".to_owned()),
                api_level: None,
                template: ProjectTemplate::Arkts,
            },
            &context(directory.path()),
        )
        .unwrap();

        let app = crate::project::read_json5(&root.join("AppScope/app.json5")).unwrap();
        assert_eq!(
            app.pointer("/app/bundleName")
                .and_then(serde_json::Value::as_str),
            Some("com.example.demo")
        );
    }

    #[test]
    fn derives_the_default_bundle_name_from_the_application_name() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("default-bundle");

        handle(
            NewArgs {
                project_path: Some(root.clone()),
                app_name: "My Demo-App_2".to_owned(),
                bundle_name: None,
                api_level: None,
                template: ProjectTemplate::Arkts,
            },
            &context(directory.path()),
        )
        .unwrap();

        let app = crate::project::read_json5(&root.join("AppScope/app.json5")).unwrap();
        assert_eq!(
            app.pointer("/app/bundleName")
                .and_then(serde_json::Value::as_str),
            Some("com.example.mydemoapp_2")
        );
        let profile = fs::read_to_string(root.join("build-profile.json5")).unwrap();
        assert!(profile.contains("26.0.0"));
    }

    #[test]
    fn creates_a_project_with_json_safe_names_and_requested_api_level() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("generated");

        handle(
            NewArgs {
                project_path: Some(root.clone()),
                app_name: "Demo \"App\"".to_owned(),
                bundle_name: Some("com.acme.demo".to_owned()),
                api_level: Some(20),
                template: ProjectTemplate::Arkts,
            },
            &context(directory.path()),
        )
        .unwrap();

        let app = crate::project::read_json5(&root.join("AppScope/app.json5")).unwrap();
        assert_eq!(
            app.pointer("/app/label")
                .and_then(serde_json::Value::as_str),
            Some("$string:app_name")
        );
        assert_eq!(
            app.pointer("/app/bundleName")
                .and_then(serde_json::Value::as_str),
            Some("com.acme.demo")
        );
        let strings: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(root.join("AppScope/resources/base/element/string.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            strings
                .pointer("/string/0/value")
                .and_then(serde_json::Value::as_str),
            Some("Demo \"App\"")
        );
        let profile = fs::read_to_string(root.join("build-profile.json5")).unwrap();
        assert!(profile.contains("6.0.0(20)"));
    }

    #[test]
    fn rejects_api_levels_missing_from_the_toolchain_map_before_writing() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("unsupported");

        let error = handle(
            NewArgs {
                project_path: Some(root.clone()),
                app_name: "Demo".to_owned(),
                bundle_name: None,
                api_level: Some(25),
                template: ProjectTemplate::Arkts,
            },
            &context(directory.path()),
        )
        .unwrap_err();

        assert!(error.to_string().contains("available values: 20, 26"));
        assert!(!root.exists());
    }

    #[test]
    fn api_level_completion_puts_the_toolchain_default_first_and_filters_prefixes() {
        let levels = vec![
            HarmonyApiLevel {
                level: 24,
                version: "6.1.1(24)".to_owned(),
            },
            HarmonyApiLevel {
                level: 26,
                version: "26.0.0".to_owned(),
            },
            HarmonyApiLevel {
                level: 10,
                version: "4.0.0(10)".to_owned(),
            },
        ];

        let candidates = api_level_candidates(OsStr::new("2"), levels, 26);
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.get_value())
                .collect::<Vec<_>>(),
            [OsStr::new("26"), OsStr::new("24")]
        );
        assert!(
            candidates[0]
                .get_help()
                .unwrap()
                .to_string()
                .contains("default")
        );
    }

    #[test]
    fn refuses_to_write_into_a_non_empty_destination() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("keep.txt");
        fs::write(&marker, "user data").unwrap();

        let error = handle(
            NewArgs {
                project_path: Some(directory.path().to_path_buf()),
                app_name: "Demo".to_owned(),
                bundle_name: None,
                api_level: None,
                template: ProjectTemplate::Arkts,
            },
            &context(directory.path()),
        )
        .unwrap_err();

        assert!(error.to_string().contains("is not empty"));
        assert_eq!(fs::read_to_string(marker).unwrap(), "user data");
    }

    #[test]
    fn creates_relative_projects_under_context_directory() {
        let directory = tempfile::tempdir().unwrap();
        handle(
            NewArgs {
                project_path: Some(PathBuf::from("relative")),
                app_name: "Demo".to_owned(),
                bundle_name: None,
                api_level: None,
                template: ProjectTemplate::Arkts,
            },
            &context(directory.path()),
        )
        .unwrap();
        assert!(
            directory
                .path()
                .join("relative/AppScope/app.json5")
                .is_file()
        );
    }

    #[test]
    fn all_templates_generate_parseable_configuration() {
        fn check_directory(path: &std::path::Path) {
            for entry in fs::read_dir(path).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    check_directory(&path);
                } else {
                    match path.extension().and_then(|extension| extension.to_str()) {
                        Some("json5") => {
                            crate::project::read_json5(&path).unwrap();
                        }
                        Some("json") => {
                            serde_json::from_str::<serde_json::Value>(
                                &fs::read_to_string(&path).unwrap(),
                            )
                            .unwrap();
                        }
                        Some("toml") => {
                            toml::from_str::<toml::Value>(&fs::read_to_string(&path).unwrap())
                                .unwrap();
                        }
                        _ => {}
                    }
                }
            }
        }

        for template in [
            ProjectTemplate::Arkts,
            ProjectTemplate::NativeCpp,
            ProjectTemplate::NativeRust,
        ] {
            let directory = tempfile::tempdir().unwrap();
            handle(
                NewArgs {
                    project_path: Some(directory.path().to_path_buf()),
                    app_name: "示例 \"App\"\n".to_owned(),
                    bundle_name: Some("com.example.demo".to_owned()),
                    api_level: Some(20),
                    template,
                },
                &context(directory.path()),
            )
            .unwrap();
            check_directory(directory.path());
        }
    }

    #[test]
    fn creates_a_native_cpp_project() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("native");

        handle(
            NewArgs {
                project_path: Some(root.clone()),
                app_name: "Native Demo".to_owned(),
                bundle_name: None,
                api_level: Some(26),
                template: ProjectTemplate::NativeCpp,
            },
            &context(directory.path()),
        )
        .unwrap();

        assert!(root.join("entry/src/main/cpp/CMakeLists.txt").is_file());
        assert!(root.join("entry/src/main/cpp/napi_init.cpp").is_file());
        let build_profile =
            crate::project::read_json5(&root.join("entry/build-profile.json5")).unwrap();
        assert_eq!(
            build_profile
                .pointer("/buildOption/externalNativeOptions/abiFilters")
                .and_then(serde_json::Value::as_array)
                .unwrap(),
            &["arm64-v8a", "x86_64"]
        );
        let cmake = fs::read_to_string(root.join("entry/src/main/cpp/CMakeLists.txt")).unwrap();
        assert!(cmake.contains("add_library(entry SHARED napi_init.cpp)"));
        let package = crate::project::read_json5(&root.join("entry/oh-package.json5")).unwrap();
        assert_eq!(
            package
                .pointer("/dependencies/libentry.so")
                .and_then(serde_json::Value::as_str),
            Some("file:./src/main/cpp/types/libentry")
        );
    }

    #[test]
    fn creates_a_native_rust_project() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("rust");

        handle(
            NewArgs {
                project_path: Some(root.clone()),
                app_name: "Rust Demo".to_owned(),
                bundle_name: None,
                api_level: Some(26),
                template: ProjectTemplate::NativeRust,
            },
            &context(directory.path()),
        )
        .unwrap();

        assert!(root.join("entry/src/main/rs/Cargo.toml").is_file());
        assert!(root.join("entry/src/main/rs/lib.rs").is_file());
        // hvigor only runs the native CMake pipeline when a `src/main/cpp`
        // source set exists, so the template must ship this marker directory.
        assert!(root.join("entry/src/main/cpp/.gitkeep").is_file());
        let lib = fs::read_to_string(root.join("entry/src/main/rs/lib.rs")).unwrap();
        assert!(lib.contains("#[napi]"));
        let build_profile =
            crate::project::read_json5(&root.join("entry/build-profile.json5")).unwrap();
        assert_eq!(
            build_profile
                .pointer("/buildOption/externalNativeOptions/abiFilters")
                .and_then(serde_json::Value::as_array)
                .unwrap(),
            &["arm64-v8a", "x86_64"]
        );
        let cmake = fs::read_to_string(root.join("entry/src/main/rs/CMakeLists.txt")).unwrap();
        assert!(cmake.contains("CARGO_EXECUTABLE"));
        let package = crate::project::read_json5(&root.join("entry/oh-package.json5")).unwrap();
        assert_eq!(
            package
                .pointer("/dependencies/libentry.so")
                .and_then(serde_json::Value::as_str),
            Some("file:./src/main/rs/types/libentry")
        );
    }

    #[test]
    fn generated_projects_match_the_committed_template_contract() {
        for (template, project_fixture, entry_fixture) in [
            (
                ProjectTemplate::Arkts,
                "project-build-profile-api26.json5",
                Some("entry-build-profile-arkts.json5"),
            ),
            (
                ProjectTemplate::NativeCpp,
                "project-build-profile-native-cpp.json5",
                Some("entry-build-profile-native-cpp.json5"),
            ),
            (
                ProjectTemplate::NativeRust,
                "project-build-profile-api26.json5",
                None,
            ),
        ] {
            let (_directory, root) = generate(template, Some(26), &contract_levels());
            assert_eq!(
                product_build_option(&root),
                contract_fixture(project_fixture)["buildOption"],
                "{} product build options",
                template.name()
            );

            let entry =
                crate::project::read_json5(&root.join("entry/build-profile.json5")).unwrap();
            match entry_fixture {
                Some(name) => assert_eq!(
                    entry,
                    contract_fixture(name),
                    "{} module build options",
                    template.name()
                ),
                None => {
                    // Rust reuses the ArkTS module contract and differs only in
                    // the native source set and by omitting C++ symbol stripping.
                    let expected = contract_fixture("entry-build-profile-arkts.json5");
                    assert_eq!(entry["apiType"], expected["apiType"]);
                    assert_eq!(
                        entry["buildOption"]["resOptions"],
                        expected["buildOption"]["resOptions"]
                    );
                    assert_eq!(entry["buildOptionSet"], expected["buildOptionSet"]);
                    assert_eq!(entry["targets"], expected["targets"]);
                    assert_eq!(
                        entry["buildOption"]["externalNativeOptions"]["path"],
                        "./src/main/rs/CMakeLists.txt"
                    );
                    assert!(entry["buildOptionSet"][0].get("nativeLib").is_none());
                }
            }

            assert_eq!(
                crate::project::read_json5(&root.join("code-linter.json5")).unwrap(),
                contract_fixture("code-linter.json5"),
                "{} lint policy",
                template.name()
            );
        }
    }

    #[test]
    fn generated_projects_follow_the_committed_api_level_conditions() {
        let levels = contract_levels();
        for api_level in [10, 11] {
            let (_directory, root) = generate(ProjectTemplate::Arkts, Some(api_level), &levels);
            assert_eq!(
                product_build_option(&root),
                contract_fixture("project-build-profile-api11.json5")["buildOption"],
                "API {api_level} strict mode"
            );
            assert_eq!(
                crate::project::read_json5(&root.join("entry/build-profile.json5")).unwrap(),
                contract_fixture("entry-build-profile-arkts.json5"),
                "API {api_level} module build options"
            );
        }

        let (_directory, root) = generate(ProjectTemplate::Arkts, Some(12), &levels);
        assert_eq!(
            product_build_option(&root),
            contract_fixture("project-build-profile-api26.json5")["buildOption"],
            "API 12 strict mode"
        );

        let (_directory, root) = generate(ProjectTemplate::Arkts, None, &levels);
        assert_eq!(
            product_build_option(&root),
            contract_fixture("project-build-profile-api26.json5")["buildOption"],
            "the default API level uses the same condition"
        );

        // The module contract drops the release block below API 10
        // (`addObfuscationConfig`); current toolchains no longer map such levels,
        // so this boundary is exercised with a synthetic level list.
        let (_directory, root) = generate(
            ProjectTemplate::Arkts,
            Some(9),
            &[
                HarmonyApiLevel {
                    level: 9,
                    version: "3.1.0(9)".to_owned(),
                },
                HarmonyApiLevel {
                    level: 26,
                    version: "26.0.0".to_owned(),
                },
            ],
        );
        assert_eq!(
            product_build_option(&root),
            contract_fixture("project-build-profile-api11.json5")["buildOption"],
            "API 9 strict mode"
        );
        let entry = crate::project::read_json5(&root.join("entry/build-profile.json5")).unwrap();
        assert_eq!(entry["apiType"], "stageMode");
        assert!(entry.get("buildOptionSet").is_none());
        assert_eq!(
            entry["buildOption"]["resOptions"]["copyCodeResource"]["enable"],
            false
        );
    }
}
