// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! `hapx build`: prepare the project, then assemble the selected modules.
//!
//! The command is thin on purpose. Discovery ([`Project::discover`]) and the
//! toolchain resolution belong to their owning modules, the engineering
//! selection is [`ProjectSelection`]'s (shared with `hapx sync`), and the
//! installation and configuration synchronization are
//! [`crate::prepare`]'s plan and execution. This module contributes exactly
//! what is build-specific: the assemble task the selected module kinds map to
//! and the hvigor command that runs it — and it runs that command only after
//! the shared preparation succeeded.
//!
//! That order is the contract behind `hapx sync`: the same
//! [`PreparationPlan`](crate::prepare::PreparationPlan) that `hapx sync` runs
//! is this command's precondition, so a failed installation or a failed
//! synchronization stops the build before `assembleHap`/`assembleHsp`/
//! `assembleHar` starts, and `hapx build` and `hapx sync` cannot disagree about
//! which dependencies and configuration they prepared.

use std::{ffi::OsStr, path::Path};

use anyhow::Result;

use crate::{
    context::Context,
    output::{self, Status},
    prepare::{self, DependencyArgs},
    process,
    project::{
        Project,
        ide_selection::IdeArgs,
        selection::{ProjectSelection, SelectionArgs},
    },
    toolchain::Toolchain,
};

/// The engineering selection plus dependency preparation, shared with `hapx
/// sync`.
///
/// Both fields are flattened from their owning modules, so the defaults,
/// completions, accepted spellings and validation are those definitions by
/// construction; this struct only decides that `build` accepts both groups.
#[derive(clap::Args, Debug, Clone)]
#[command(mut_arg("modules", |arg| arg
    .help("Modules to compile, as module or module@target; does not narrow ohpm's project-wide installation or Hvigor's configuration synchronization")
    .long_help("Modules to compile, as module or module@target. Repeated flags and comma-separated lists are accepted. At the project root the implicit selection is the product's effective module set; inside a module, that module is selected. This never narrows `ohpm install --all` or Hvigor's project-wide configuration synchronization.")))]
pub(crate) struct BuildArgs {
    #[command(flatten)]
    pub selection: SelectionArgs,
    #[command(flatten)]
    pub dependency: DependencyArgs,
    #[command(flatten)]
    pub ide: IdeArgs,
}

pub(crate) fn handle(args: BuildArgs, context: &Context) -> Result<()> {
    let project = Project::discover(&context.cwd)?;
    let selection = ProjectSelection::resolve_with_ide(
        &project,
        &args.selection,
        &context.cwd,
        args.ide.use_ide,
    )?;
    let toolchain = context.toolchain()?;
    build_project(&project, &toolchain, &selection, &args.dependency, context)
}

pub(crate) fn build_project(
    project: &Project,
    toolchain: &Toolchain,
    selection: &ProjectSelection,
    dependency: &DependencyArgs,
    context: &Context,
) -> Result<()> {
    let registry = dependency.resolve(&selection.root)?;
    let plan = build_plan(
        project,
        toolchain,
        selection,
        registry.as_deref(),
        std::env::var_os("PATH").as_deref(),
        &context.proxy,
    )?;
    if context.verbose {
        for line in context.proxy.describe() {
            output::detail(context, line);
        }
        for line in prepare::describe(&plan.preparation) {
            output::detail(context, line);
        }
        output::detail(
            context,
            format_args!(
                "assemble {} {}",
                plan.assemble.program.display(),
                plan.assemble
                    .args
                    .iter()
                    .map(|value| value.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
        );
    }
    output::status(context, Status::Building, "project");
    execute_build_plan(context, &plan, &process::SystemCommandExecutor)?;
    output::status(context, Status::Finished, "build");
    Ok(())
}

/// Run the shared preparation, then assemble.
///
/// A failed preparation never reaches `assemble`: the outcome is converted to
/// the preparation error first, which is what makes the ordering a property of
/// the code rather than of the tool's own error output.
fn execute_build_plan(
    context: &Context,
    plan: &BuildPlan,
    executor: &impl process::CommandExecutor,
) -> Result<()> {
    let outcome = prepare::execute(context, &plan.preparation, executor);
    if context.verbose {
        for line in prepare::describe_outcome(&outcome) {
            output::detail(context, line);
        }
    }
    outcome.into_result()?;
    executor.run(context, &plan.assemble)
}

/// The immutable plan one build executes.
///
/// It is `pub(crate)` because `hapx check` consumes the same value (issue
/// check's "compile-plan" is this type, produced by this function and
/// carrying the same [`ProjectSelection`], preparation and Hvigor invocation.
/// A second builder would be a second selection rule; there is one.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BuildPlan {
    pub preparation: prepare::PreparationPlan,
    pub assemble: process::CommandSpec,
}

pub(crate) fn build_plan(
    project: &Project,
    toolchain: &Toolchain,
    selection: &ProjectSelection,
    registry: Option<&str>,
    inherited_path: Option<&OsStr>,
    proxy: &crate::proxy::ProxyPlan,
) -> Result<BuildPlan> {
    let preparation = prepare::plan(
        project,
        selection,
        registry,
        toolchain,
        inherited_path,
        proxy,
    )?;
    let specs = selection.specs();
    let mut assemble_args = module_tasks(project, &specs);
    assemble_args.extend([
        "--mode".to_owned(),
        "module".to_owned(),
        "-p".to_owned(),
        format!("module={}", specs.join(",")),
        "-p".to_owned(),
        format!("product={}", selection.product),
        "-p".to_owned(),
        format!("buildMode={}", selection.build_mode),
        "--analyze=normal".to_owned(),
        "--parallel".to_owned(),
        "--incremental".to_owned(),
    ]);
    let assemble = prepare::hvigor_spec(
        &preparation.toolchain,
        &selection.root,
        &assemble_args,
        proxy,
    );
    Ok(BuildPlan {
        preparation,
        assemble,
    })
}

fn module_tasks(project: &Project, specs: &[String]) -> Vec<String> {
    let mut tasks = Vec::new();
    for spec in specs {
        let name = spec.split('@').next().unwrap_or(spec);
        let kind = project
            .modules
            .iter()
            .find(|module| module.name == name)
            .and_then(|module| {
                crate::project::read_json5(&module.source_dir.join("src/main/module.json5")).ok()
            })
            .and_then(|value| {
                value
                    .pointer("/module/type")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            });
        let task = match kind.as_deref() {
            Some("shared") => "assembleHsp",
            Some("har") => "assembleHar",
            _ => "assembleHap",
        };
        if !tasks.iter().any(|value| value == task) {
            tasks.push(task.to_owned());
        }
    }
    tasks
}

/// Run one hvigor command with the selected toolchain.
///
/// `clean` and other maintenance commands use this builder instead of keeping
/// their own copy of the `node <hvigorw.js>` invocation and its environment.
pub(crate) fn hvigor(
    context: &Context,
    toolchain: &Toolchain,
    cwd: &Path,
    args: &[&str],
) -> Result<()> {
    let toolchain =
        prepare::ToolchainContext::resolve(toolchain, std::env::var_os("PATH").as_deref())?;
    let spec = prepare::hvigor_spec(
        &toolchain,
        cwd,
        &args
            .iter()
            .map(|value| (*value).to_owned())
            .collect::<Vec<_>>(),
        &context.proxy,
    );
    if context.verbose {
        for line in context.proxy.describe() {
            output::detail(context, line);
        }
    }
    process::run_spec(context, &spec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::Module;
    use std::{fs, path::PathBuf};

    fn toolchain(root: PathBuf) -> Toolchain {
        Toolchain {
            kind: "ide".to_owned(),
            main: "6.1.1.290".to_owned(),
            name: "build-plan-test".to_owned(),
            root,
            sdk: "6.0.0.47".to_owned(),
            status: "ok".to_owned(),
        }
    }

    fn context(root: &Path) -> Context {
        Context {
            verbose: false,
            quiet: false,
            requested_toolchain: None,
            cwd: root.to_path_buf(),
            proxy: Default::default(),
            http: Default::default(),
            language_mode: None,
        }
    }

    fn text_args(spec: &process::CommandSpec) -> Vec<String> {
        spec.args
            .iter()
            .map(|value| value.to_string_lossy().into_owned())
            .collect()
    }

    fn env_value<'a>(spec: &'a process::CommandSpec, key: &str) -> Option<&'a OsStr> {
        spec.env
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_os_str())
    }

    /// The three inputs `prepare::plan` validates before any process starts.
    fn write_required_inputs(root: &Path) {
        fs::create_dir_all(root.join("hvigor")).unwrap();
        fs::write(root.join("hvigor/hvigor-config.json5"), "{}").unwrap();
        fs::write(
            root.join("oh-package.json5"),
            "{ name: 'demo', dependencies: { '@ohos/hypium': '1.0.25' } }",
        )
        .unwrap();
        fs::create_dir_all(root.join("oh_modules")).unwrap();
    }

    fn selection(
        project: &Project,
        product: &str,
        modules: Vec<String>,
        build_mode: &str,
        from: &Path,
    ) -> ProjectSelection {
        ProjectSelection::resolve(
            project,
            &SelectionArgs {
                product: Some(product.to_owned()),
                modules,
                build_mode: Some(build_mode.to_owned()),
            },
            from,
        )
        .unwrap()
    }

    #[test]
    fn build_plan_contains_all_commands_arguments_and_environment() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("build-profile.json5"),
            "{ app: { products: [{ name: 'beta' }], buildModeSet: [{ name: 'debug' }, { name: 'release' }] }, modules: [{ name: 'entry', targets: [{ name: 'default', applyToProducts: ['beta'] }] }, { name: 'shared' }] }",
        )
        .unwrap();
        for (name, kind) in [("entry", "entry"), ("shared", "shared")] {
            let main = directory.path().join(name).join("src/main");
            fs::create_dir_all(&main).unwrap();
            fs::write(
                main.join("module.json5"),
                format!("{{ module: {{ type: '{kind}' }} }}"),
            )
            .unwrap();
        }
        write_required_inputs(directory.path());
        let project = Project::load(directory.path().to_path_buf()).unwrap();
        let toolchain = toolchain(PathBuf::from("/opt/deveco"));
        let selection = selection(
            &project,
            "beta",
            vec!["entry@default".to_owned(), "shared".to_owned()],
            "release",
            directory.path(),
        );
        let inherited_path =
            std::env::join_paths([Path::new("/usr/bin"), Path::new("/bin")]).unwrap();

        let plan = build_plan(
            &project,
            &toolchain,
            &selection,
            None,
            Some(&inherited_path),
            &Default::default(),
        )
        .unwrap();

        assert_eq!(
            plan.preparation.install.program,
            PathBuf::from("/opt/deveco/tools/ohpm/bin/ohpm")
        );
        assert_eq!(text_args(&plan.preparation.install), ["install", "--all"]);
        assert_eq!(
            plan.preparation.install.cwd.as_deref(),
            Some(directory.path())
        );
        assert_eq!(
            text_args(&plan.preparation.sync)
                .into_iter()
                .map(|arg| arg.replace('\\', "/"))
                .collect::<Vec<_>>(),
            [
                "/opt/deveco/tools/hvigor/bin/hvigorw.js",
                "--sync",
                "-p",
                "product=beta",
                "-p",
                "buildMode=release",
                "--analyze=normal",
                "--parallel",
                "--incremental",
            ]
        );
        assert_eq!(
            text_args(&plan.assemble)
                .into_iter()
                .map(|arg| arg.replace('\\', "/"))
                .collect::<Vec<_>>(),
            [
                "/opt/deveco/tools/hvigor/bin/hvigorw.js",
                "assembleHap",
                "assembleHsp",
                "--mode",
                "module",
                "-p",
                "module=entry@default,shared",
                "-p",
                "product=beta",
                "-p",
                "buildMode=release",
                "--analyze=normal",
                "--parallel",
                "--incremental",
            ]
        );
        let expected_path = std::env::join_paths([
            Path::new("/opt/deveco").join("jbr").join("bin"),
            Path::new("/usr/bin").to_path_buf(),
            Path::new("/bin").to_path_buf(),
        ])
        .unwrap();
        let sdk_home = Path::new("/opt/deveco").join("sdk");
        let java_home = Path::new("/opt/deveco").join("jbr");
        for spec in [&plan.preparation.sync, &plan.assemble] {
            assert_eq!(
                spec.program,
                PathBuf::from("/opt/deveco/tools/node/bin/node")
            );
            assert_eq!(spec.cwd.as_deref(), Some(directory.path()));
            assert_eq!(
                env_value(spec, "DEVECO_SDK_HOME"),
                Some(sdk_home.as_os_str())
            );
            assert_eq!(env_value(spec, "JAVA_HOME"), Some(java_home.as_os_str()));
            assert_eq!(env_value(spec, "PATH"), Some(expected_path.as_os_str()));
        }
    }

    #[test]
    fn build_plan_uses_the_ide_product_mode_and_module_target() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::write(
            root.join("build-profile.json5"),
            r#"{
                app: {
                    products: [{ name: 'default' }, { name: 'tablet' }],
                    buildModeSet: [{ name: 'debug' }, { name: 'release' }],
                },
                modules: [{
                    name: 'entry',
                    targets: [
                        { name: 'default', applyToProducts: ['default'] },
                        { name: 'tablet', applyToProducts: ['tablet'] },
                    ],
                }],
            }"#,
        )
        .unwrap();
        fs::create_dir_all(root.join("entry/src/main")).unwrap();
        fs::write(
            root.join("entry/src/main/module.json5"),
            "{ module: { type: 'entry' } }",
        )
        .unwrap();
        write_required_inputs(root);
        let project_cache = root.join(".idea/.deveco/project.cache.json");
        fs::create_dir_all(project_cache.parent().unwrap()).unwrap();
        fs::write(
            &project_cache,
            r#"{"CommonInfo":{"project.ide.version":"26.0.0.851","current.select.product":"tablet","current.select.buildMode":"release"}}"#,
        )
        .unwrap();
        let module_cache = root.join(".idea/.deveco/module/entry.cache.json");
        fs::create_dir_all(module_cache.parent().unwrap()).unwrap();
        fs::write(
            &module_cache,
            r#"{"CommonInfo":{"current.select.target":"tablet"}}"#,
        )
        .unwrap();
        let project = Project::load(root.to_path_buf()).unwrap();
        let selection = ProjectSelection::resolve_with_ide(
            &project,
            &SelectionArgs {
                product: None,
                modules: Vec::new(),
                build_mode: None,
            },
            root,
            true,
        )
        .unwrap();

        let plan = build_plan(
            &project,
            &toolchain(PathBuf::from("/opt/deveco")),
            &selection,
            None,
            None,
            &Default::default(),
        )
        .unwrap();

        assert_eq!(selection.product, "tablet");
        assert_eq!(selection.build_mode, "release");
        assert_eq!(selection.specs(), ["entry@tablet"]);
        for spec in [&plan.preparation.sync, &plan.assemble] {
            let arguments = text_args(spec);
            assert!(
                arguments
                    .windows(2)
                    .any(|pair| pair == ["-p", "product=tablet"]),
                "{arguments:?}"
            );
            assert!(
                arguments
                    .windows(2)
                    .any(|pair| pair == ["-p", "buildMode=release"]),
                "{arguments:?}"
            );
        }
        assert!(
            text_args(&plan.assemble)
                .windows(2)
                .any(|pair| pair == ["-p", "module=entry@tablet"]),
            "{:?}",
            text_args(&plan.assemble)
        );
    }

    #[test]
    fn build_from_a_module_uses_the_project_root_and_infers_the_module() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let module = root.join("entry");
        let nested = module.join("src/main/ets");
        fs::create_dir_all(root.join("hvigor")).unwrap();
        fs::create_dir_all(&nested).unwrap();
        fs::write(root.join("hvigor/hvigor-config.json5"), "{}").unwrap();
        fs::write(
            root.join("build-profile.json5"),
            "{ app: { buildModeSet: [{ name: 'debug' }, { name: 'release' }] }, modules: [{ name: 'entry', srcPath: './entry' }] }",
        )
        .unwrap();
        fs::write(module.join("build-profile.json5"), "{ targets: [] }").unwrap();
        fs::write(
            module.join("src/main/module.json5"),
            "{ module: { type: 'entry' } }",
        )
        .unwrap();
        write_required_inputs(root);
        let project = Project::discover(&nested).unwrap();
        let selection = selection(&project, "default", Vec::new(), "debug", &nested);

        let plan = build_plan(
            &project,
            &toolchain(PathBuf::from("/opt/deveco")),
            &selection,
            None,
            None,
            &Default::default(),
        )
        .unwrap();

        #[cfg(not(windows))]
        let expected_root = arkts_lsp::text::normalize_path_spelling(root.canonicalize().unwrap());
        #[cfg(windows)]
        let expected_root = arkts_lsp::text::normalize_path_spelling(root);
        assert_eq!(project.root, expected_root);
        assert_eq!(
            plan.preparation.install.cwd.as_deref(),
            Some(project.root.as_path())
        );
        assert!(
            text_args(&plan.assemble)
                .windows(2)
                .any(|pair| pair == ["-p", "module=entry"])
        );
    }

    #[test]
    fn module_tasks_select_artifact_kinds_and_collapse_duplicate_tasks() {
        let directory = tempfile::tempdir().unwrap();
        let modules = [
            ("entry", "entry"),
            ("shared_a", "shared"),
            ("shared_b", "shared"),
            ("library", "har"),
            ("unknown", "feature"),
        ]
        .into_iter()
        .map(|(name, kind)| {
            let source_dir = directory.path().join(name);
            fs::create_dir_all(source_dir.join("src/main")).unwrap();
            fs::write(
                source_dir.join("src/main/module.json5"),
                format!("{{ module: {{ type: '{kind}' }} }}"),
            )
            .unwrap();
            Module {
                name: name.to_owned(),
                source_dir,
                targets: Vec::new(),
            }
        })
        .collect();
        let project = Project {
            root: directory.path().to_path_buf(),
            modules,
            bundle_name: None,
        };

        assert_eq!(
            module_tasks(
                &project,
                &[
                    "shared_a@default".to_owned(),
                    "entry".to_owned(),
                    "shared_b".to_owned(),
                    "library".to_owned(),
                    "unknown".to_owned(),
                ]
            ),
            ["assembleHsp", "assembleHap", "assembleHar"]
        );
    }

    /// Records every command, so the build's ordering is assertable without a
    /// toolchain.
    struct RecordingExecutor {
        commands: std::rc::Rc<std::cell::RefCell<Vec<process::CommandSpec>>>,
        fail_on: Option<&'static str>,
    }

    impl RecordingExecutor {
        fn new(fail_on: Option<&'static str>) -> Self {
            Self {
                commands: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
                fail_on,
            }
        }

        fn names(&self) -> Vec<String> {
            self.commands
                .borrow()
                .iter()
                .map(|spec| {
                    spec.failure_name
                        .clone()
                        .unwrap_or_else(|| spec.program.display().to_string())
                })
                .collect()
        }
    }

    impl process::CommandExecutor for RecordingExecutor {
        fn run(&self, _context: &Context, spec: &process::CommandSpec) -> Result<()> {
            self.commands.borrow_mut().push(spec.clone());
            if self.fail_on == spec.failure_name.as_deref() {
                anyhow::bail!("{} failed", spec.failure_name.as_deref().unwrap_or("tool"))
            }
            Ok(())
        }

        fn capture(&self, context: &Context, spec: &process::CommandSpec) -> Result<String> {
            self.run(context, spec).map(|()| String::new())
        }

        fn replace(&self, _context: &Context, _spec: &process::CommandSpec) -> Result<()> {
            Ok(())
        }
    }

    fn proxy_config() -> crate::proxy::ProxyPlan {
        crate::proxy::ProxyConfig::resolve(
            &crate::cli::ProxyArgs {
                proxy: Some("http://proxy.example:8080".to_owned()),
                proxy_user: Some("proxy-user".to_owned()),
                proxy_password: Some("sample-secret".to_owned()),
                ..Default::default()
            },
            &|_| None,
        )
        .unwrap()
        .activate()
        .unwrap()
    }

    fn ntlm_proxy_config() -> crate::proxy::ProxyPlan {
        crate::proxy::ProxyConfig::resolve(
            &crate::cli::ProxyArgs {
                proxy: Some("http://proxy.example:8080".to_owned()),
                proxy_auth: Some(crate::cli::ProxyAuthChoice::Ntlm),
                proxy_user: Some("proxy-user".to_owned()),
                proxy_password: Some("sample-secret".to_owned()),
                proxy_domain: Some("CORP".to_owned()),
                ..Default::default()
            },
            &|_| None,
        )
        .unwrap()
        .activate()
        .unwrap()
    }

    fn prepared_plan() -> (tempfile::TempDir, BuildPlan) {
        prepared_plan_with_proxy(&Default::default())
    }

    fn prepared_plan_with_proxy(proxy: &crate::proxy::ProxyPlan) -> (tempfile::TempDir, BuildPlan) {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("build-profile.json5"),
            "{ app: { buildModeSet: [{ name: 'debug' }, { name: 'release' }] }, modules: [{ name: 'entry', targets: [{ name: 'default' }] }] }",
        )
        .unwrap();
        let main = directory.path().join("entry/src/main");
        fs::create_dir_all(&main).unwrap();
        fs::write(main.join("module.json5"), "{ module: { type: 'entry' } }").unwrap();
        write_required_inputs(directory.path());
        let project = Project::load(directory.path().to_path_buf()).unwrap();
        let selection = selection(&project, "default", Vec::new(), "debug", directory.path());
        let plan = build_plan(
            &project,
            &toolchain(PathBuf::from("/opt/deveco")),
            &selection,
            None,
            None,
            proxy,
        )
        .unwrap();
        (directory, plan)
    }

    #[test]
    fn build_plan_carries_the_proxy_to_ohpm_hvigor_and_assemble() {
        let (directory, plan) = prepared_plan_with_proxy(&proxy_config());
        let expected_url = "http://proxy-user:sample-secret@proxy.example:8080";
        for spec in [
            &plan.preparation.install,
            &plan.preparation.sync,
            &plan.assemble,
        ] {
            assert_eq!(
                env_value(spec, "HTTP_PROXY"),
                Some(OsStr::new(expected_url)),
                "{}",
                spec.program.display()
            );
            assert_eq!(
                env_value(spec, "http_proxy"),
                Some(OsStr::new(expected_url))
            );
            assert_eq!(env_value(spec, "NODE_USE_ENV_PROXY"), Some(OsStr::new("1")));
            let debug = format!("{spec:?}");
            assert!(!debug.contains("sample-secret"), "{debug}");
        }

        let executor = RecordingExecutor::new(None);
        execute_build_plan(&context(directory.path()), &plan, &executor).unwrap();
        let recorded = executor.commands.borrow();
        assert_eq!(recorded.len(), 3);
        for spec in recorded.iter() {
            assert_eq!(
                env_value(spec, "HTTPS_PROXY"),
                Some(OsStr::new(expected_url)),
                "{}",
                spec.program.display()
            );
        }
    }

    #[test]
    fn build_plan_routes_ntlm_tools_to_the_loopback_forwarder() {
        let (_, plan) = prepared_plan_with_proxy(&ntlm_proxy_config());
        for spec in [
            &plan.preparation.install,
            &plan.preparation.sync,
            &plan.assemble,
        ] {
            let url = env_value(spec, "HTTPS_PROXY")
                .expect("a routed endpoint")
                .to_string_lossy()
                .into_owned();
            assert!(url.starts_with("http://hapx:"), "{url}");
            assert!(url.contains("@127.0.0.1:"), "{url}");
            assert!(!url.contains("proxy-user"), "{url}");
            assert!(!url.contains("sample-secret"), "{url}");
            assert_eq!(
                env_value(spec, "HTTP_PROXY").unwrap(),
                env_value(spec, "HTTPS_PROXY").unwrap()
            );
            assert_eq!(env_value(spec, "NODE_USE_ENV_PROXY"), Some(OsStr::new("1")));
            for name in crate::proxy::HAPX_ENVIRONMENT {
                assert!(
                    spec.env_remove
                        .iter()
                        .any(|key| key.to_string_lossy() == *name),
                    "{name} must be removed from {}",
                    spec.program.display()
                );
            }
        }
    }

    #[test]
    fn configured_registry_from_a_module_reaches_install_and_failure_stops_build() {
        let (directory, _) = prepared_plan();
        let root = directory.path();
        fs::create_dir_all(root.join(".hapx")).unwrap();
        let config = root.join(".hapx/config.toml");
        let contents = "[ohpm]\nregistry = 'https://registry.example/ohpm/'\n";
        fs::write(&config, contents).unwrap();
        let nested = root.join("entry/src/main");
        let project = Project::discover(&nested).unwrap();
        let selected = selection(&project, "default", Vec::new(), "debug", &nested);
        let registry =
            crate::ohpm::resolve_registry(None, &project.root, &root.join("absent-user.toml"))
                .unwrap();
        let plan = build_plan(
            &project,
            &toolchain(PathBuf::from("/opt/deveco")),
            &selected,
            registry.as_deref(),
            None,
            &Default::default(),
        )
        .unwrap();
        for fail_on in [None, Some("ohpm"), Some("hvigor")] {
            let executor = RecordingExecutor::new(fail_on);
            let result = execute_build_plan(&context(root), &plan, &executor);
            assert_eq!(result.is_err(), fail_on.is_some());
            assert_eq!(
                executor.names().len(),
                match fail_on {
                    None => 3,
                    Some("ohpm") => 1,
                    _ => 2,
                }
            );
            let commands = executor.commands.borrow();
            assert_eq!(
                text_args(&commands[0]),
                [
                    "install",
                    "--all",
                    "--registry",
                    "https://registry.example/ohpm/"
                ]
            );
            assert_eq!(commands[0].cwd.as_deref(), Some(project.root.as_path()));
            assert_eq!(fs::read_to_string(&config).unwrap(), contents);
        }
    }

    #[test]
    fn a_successful_build_prepares_then_assembles() {
        let (directory, plan) = prepared_plan();
        let executor = RecordingExecutor::new(None);

        execute_build_plan(&context(directory.path()), &plan, &executor).unwrap();

        assert_eq!(executor.names(), ["ohpm", "hvigor", "hvigor"]);
        assert!(
            text_args(&executor.commands.borrow()[2]).contains(&"assembleHap".to_owned()),
            "the last command is the assembly"
        );
    }

    #[test]
    fn a_failed_installation_stops_the_build_before_sync_and_assemble() {
        let (directory, plan) = prepared_plan();
        let executor = RecordingExecutor::new(Some("ohpm"));

        let error = execute_build_plan(&context(directory.path()), &plan, &executor)
            .unwrap_err()
            .to_string();

        assert!(
            error.contains("preparation failed at the install stage"),
            "{error}"
        );
        assert_eq!(executor.names(), ["ohpm"]);
    }

    #[test]
    fn a_failed_sync_stops_the_build_before_assemble() {
        let (directory, plan) = prepared_plan();
        let executor = RecordingExecutor::new(Some("hvigor"));

        let error = execute_build_plan(&context(directory.path()), &plan, &executor)
            .unwrap_err()
            .to_string();

        assert!(
            error.contains("preparation failed at the sync stage"),
            "{error}"
        );
        assert_eq!(
            executor.names(),
            ["ohpm", "hvigor"],
            "the assembly must not start after a failed preparation"
        );
    }
}
