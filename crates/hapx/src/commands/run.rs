use std::ffi::OsStr;

use anyhow::{Context as _, Result, bail};
use clap::Args;
use clap_complete::{ArgValueCompleter, CompletionCandidate};

use super::device::complete_devices;
use crate::{
    completion::complete,
    context::Context,
    output::{self, Status},
    prepare::DependencyArgs,
    process,
    project::{
        Project,
        ide_selection::IdeArgs,
        selection::{ProjectSelection, SelectionArgs, SelectionSource},
    },
};

fn complete_abilities(current: &OsStr) -> Vec<CompletionCandidate> {
    complete(current, crate::project::completion_abilities())
}

/// The module specs `run_target` should consider.
///
/// An explicit CLI list and the IDE's module set are complete selections. The
/// implicit project rule keeps its existing working-directory inference (an
/// empty list at the project root means "all modules" to `run_target`).
fn requested_modules(
    project: &Project,
    selection: &ProjectSelection,
    cwd: &std::path::Path,
) -> Result<Vec<String>> {
    match selection.modules_source {
        SelectionSource::CommandLine | SelectionSource::Ide => {
            let specs = selection.specs();
            if selection.modules_source == SelectionSource::Ide && specs.is_empty() {
                bail!(
                    "the DevEco Studio selection for product '{}' contains no module; select a product/target in DevEco Studio or pass --modules",
                    selection.product
                );
            }
            Ok(specs)
        }
        SelectionSource::Inferred | SelectionSource::Default => Ok(project.modules_from(&[], cwd)),
    }
}

pub fn handle(args: RunArgs, context: &Context) -> Result<()> {
    let project = Project::discover(&context.cwd)?;
    let selection = ProjectSelection::resolve_with_ide(
        &project,
        &args.selection,
        &context.cwd,
        args.ide.use_ide,
    )?;
    let toolchain = context.toolchain()?;
    let requested = requested_modules(&project, &selection, &context.cwd)?;
    let (specs, ability_module, ability) =
        project.run_target(&requested, args.ability.as_deref())?;
    // Preparation, assembly, artifact lookup and launch consume one value: the
    // narrowed selection keeps the already-resolved product and build mode.
    let selection = selection.narrowed(&project, &specs, &context.cwd)?;
    // The build stage reports the selection when it runs; --skip-build does
    // not, so report the same effective selection here for --verbose.
    if context.verbose && args.skip_build {
        for line in selection.describe() {
            output::detail(context, line);
        }
    }
    let serial = crate::device::selected_serial(context, &toolchain.hdc(), args.device.as_deref())?;
    let bundle = project
        .bundle_name
        .clone()
        .context("bundleName is missing from AppScope/app.json5")?;
    if !args.skip_build {
        super::build::build_project(&project, &toolchain, &selection, &args.dependency, context)?;
    }
    let artifacts = project.find_artifacts(
        &selection.specs(),
        &selection.product,
        crate::device::is_emulator(&serial),
    )?;
    if !crate::device::is_emulator(&serial) {
        crate::signing::verify_artifacts(
            context,
            &toolchain,
            &artifacts,
            &process::SystemCommandExecutor,
        )?;
    }
    let remote = format!("/data/local/tmp/hapx-{}", std::process::id());
    let install = super::install::install_plan(&toolchain.hdc(), &serial, &artifacts, &remote)?;
    let launch = launch_plan(
        &toolchain.hdc(),
        &serial,
        &bundle,
        &ability_module,
        &ability,
        args.reinstall,
    );
    execute_deployment(context, &install, &launch, &process::SystemCommandExecutor)?;
    output::status(
        context,
        Status::Started,
        format_args!("{bundle} on {serial}"),
    );
    if args.follow {
        follow_logs(
            context,
            &toolchain.hdc(),
            &serial,
            &bundle,
            &process::SystemCommandExecutor,
        )?;
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct LaunchPlan {
    uninstall: Option<process::CommandSpec>,
    start: process::CommandSpec,
}

fn launch_plan(
    hdc: &std::path::Path,
    serial: &str,
    bundle: &str,
    ability_module: &str,
    ability: &str,
    reinstall: bool,
) -> LaunchPlan {
    let uninstall = reinstall.then(|| {
        crate::device::apply_server_reuse(&process::CommandSpec::new(hdc).args([
            "-t",
            serial,
            "shell",
            "bm",
            "uninstall",
            "-n",
            bundle,
        ]))
    });
    let start = crate::device::apply_server_reuse(&process::CommandSpec::new(hdc).args([
        "-t",
        serial,
        "shell",
        "aa",
        "start",
        "-a",
        ability,
        "-b",
        bundle,
        "-m",
        ability_module,
    ]));
    LaunchPlan { uninstall, start }
}

fn execute_deployment(
    context: &Context,
    install: &super::install::InstallPlan,
    launch: &LaunchPlan,
    executor: &impl process::CommandExecutor,
) -> Result<()> {
    if let Some(uninstall) = &launch.uninstall {
        let _ = executor.capture(context, uninstall);
    }
    super::install::execute_install_plan(context, install, executor)?;
    executor.run_silently(context, &launch.start)
}

fn follow_logs(
    context: &Context,
    hdc: &std::path::Path,
    serial: &str,
    bundle: &str,
    executor: &impl process::CommandExecutor,
) -> Result<()> {
    let pid = crate::device::pid_for_bundle_with_executor(context, hdc, serial, bundle, executor)?;
    let spec = crate::device::apply_server_reuse(
        &process::CommandSpec::new(hdc).args(["-t", serial, "shell", "hilog", "-P", &pid]),
    );
    executor.replace(context, &spec)
}

#[derive(Args, Debug)]
#[command(mut_arg("modules", |arg| arg
    .help("Modules to deploy, as module or module@target; auto-selected when unambiguous")
    .long_help("Modules to deploy, as module or module@target. Repeated flags and comma-separated lists are accepted. When omitted, the module containing the working directory is selected; at the project root the selection must still resolve to exactly one UIAbility, otherwise `--modules` or `--ability` is required. Only entry, feature and shared modules produce deployable HAP/HSP artifacts.")))]
pub struct RunArgs {
    #[command(flatten)]
    pub selection: SelectionArgs,
    #[command(flatten)]
    pub dependency: DependencyArgs,
    #[command(flatten)]
    pub ide: IdeArgs,
    /// Target device name or serial
    #[arg(long, add = ArgValueCompleter::new(complete_devices), help_heading = "Device and run")]
    pub device: Option<String>,
    /// UIAbility to start; auto-selected when unambiguous
    #[arg(long, add = ArgValueCompleter::new(complete_abilities), help_heading = "Device and run")]
    pub ability: Option<String>,
    /// Follow the started application's logs until interrupted
    ///
    /// After a successful start, hapx resolves the application's PID and
    /// replaces itself with `hdc shell hilog -P <pid>`, so the device log stays
    /// attached until interrupted.
    #[arg(long, help_heading = "Device and run")]
    pub follow: bool,
    /// Uninstall the application before installing it again
    ///
    /// The uninstall is best effort: a missing application does not stop the
    /// deployment, while install and start failures still propagate.
    #[arg(long, help_heading = "Device and run")]
    pub reinstall: bool,
    /// Install existing artifacts without building first
    ///
    /// Without this flag the command builds before deploying, so a failed build
    /// never reaches the device. With it, the existing artifacts of the
    /// selected product and modules are installed and started; missing output
    /// metadata still requires rebuilding.
    #[arg(long, help_heading = "Device and run")]
    pub skip_build: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use std::{cell::RefCell, collections::VecDeque, path::PathBuf};

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Invocation {
        Silent(process::CommandSpec),
        Capture(process::CommandSpec),
        Replace(process::CommandSpec),
    }

    #[derive(Default)]
    struct RecordingExecutor {
        invocations: RefCell<Vec<Invocation>>,
        results: RefCell<VecDeque<Result<String>>>,
    }

    impl RecordingExecutor {
        fn with_results(results: impl IntoIterator<Item = Result<String>>) -> Self {
            Self {
                invocations: RefCell::default(),
                results: RefCell::new(results.into_iter().collect()),
            }
        }

        fn result(&self) -> Result<String> {
            self.results
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Ok(String::new()))
        }
    }

    impl process::CommandExecutor for RecordingExecutor {
        fn run(&self, _context: &Context, _spec: &process::CommandSpec) -> Result<()> {
            unreachable!("deployment steps never inherit a tool's output")
        }

        fn capture(&self, _context: &Context, spec: &process::CommandSpec) -> Result<String> {
            self.invocations
                .borrow_mut()
                .push(Invocation::Capture(spec.clone()));
            self.result()
        }

        fn run_silently(&self, _context: &Context, spec: &process::CommandSpec) -> Result<()> {
            self.invocations
                .borrow_mut()
                .push(Invocation::Silent(spec.clone()));
            self.result().map(|_| ())
        }

        fn replace(&self, _context: &Context, spec: &process::CommandSpec) -> Result<()> {
            self.invocations
                .borrow_mut()
                .push(Invocation::Replace(spec.clone()));
            self.result().map(|_| ())
        }
    }

    fn context() -> Context {
        Context {
            verbose: false,
            quiet: true,
            requested_toolchain: None,
            cwd: PathBuf::from("/project"),
            proxy: Default::default(),
            http: Default::default(),
            language_mode: None,
        }
    }

    fn plans() -> (super::super::install::InstallPlan, LaunchPlan) {
        let install = super::super::install::install_plan(
            std::path::Path::new("/sdk/hdc"),
            "device-1",
            &[PathBuf::from("/outputs/app.hap")],
            "/data/local/tmp/hapx-test",
        )
        .unwrap();
        let launch = launch_plan(
            std::path::Path::new("/sdk/hdc"),
            "device-1",
            "com.example.app",
            "entry",
            "EntryAbility",
            true,
        );
        (install, launch)
    }

    #[test]
    fn follow_filters_hilog_with_the_numeric_process_id() {
        let executor =
            RecordingExecutor::with_results([Ok("1234 5678\n".to_owned()), Ok(String::new())]);

        follow_logs(
            &context(),
            std::path::Path::new("/sdk/hdc"),
            "device-1",
            "com.example.app",
            &executor,
        )
        .unwrap();

        let invocations = executor.invocations.borrow();
        assert_eq!(invocations.len(), 2);
        assert!(matches!(
            &invocations[0],
            Invocation::Capture(spec)
                if spec.args.iter().map(|arg| arg.to_string_lossy()).collect::<Vec<_>>()
                    == ["-t", "device-1", "shell", "pidof", "com.example.app"]
        ));
        assert!(matches!(
            &invocations[1],
            Invocation::Replace(spec)
                if spec.args.iter().map(|arg| arg.to_string_lossy()).collect::<Vec<_>>()
                    == ["-t", "device-1", "shell", "hilog", "-P", "1234"]
        ));
    }

    #[test]
    fn launch_plan_contains_optional_uninstall_and_complete_start_command() {
        let (_, plan) = plans();
        let uninstall = plan.uninstall.unwrap();
        let text = |spec: &process::CommandSpec| {
            spec.args
                .iter()
                .map(|value| value.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };

        assert_eq!(
            text(&uninstall),
            [
                "-t",
                "device-1",
                "shell",
                "bm",
                "uninstall",
                "-n",
                "com.example.app"
            ]
        );
        assert_eq!(
            text(&plan.start),
            [
                "-t",
                "device-1",
                "shell",
                "aa",
                "start",
                "-a",
                "EntryAbility",
                "-b",
                "com.example.app",
                "-m",
                "entry"
            ]
        );
    }

    #[test]
    fn reinstall_failure_is_best_effort_and_deployment_continues() {
        let (install, launch) = plans();
        let executor = RecordingExecutor::with_results([
            Err(anyhow!("not installed")),
            Ok(String::new()),
            Ok("install bundle successfully.\n\n__HAPX_INSTALL_STATUS__ 0 0\n".to_owned()),
            Ok(String::new()),
        ]);

        execute_deployment(&context(), &install, &launch, &executor).unwrap();

        assert_eq!(executor.invocations.borrow().len(), 4);
        assert!(matches!(
            executor.invocations.borrow().last(),
            Some(Invocation::Silent(spec)) if spec == &launch.start
        ));
    }

    #[test]
    fn ability_start_output_is_consumed_silently() {
        let (install, launch) = plans();
        let executor = RecordingExecutor::with_results([
            Ok(String::new()),
            Ok(String::new()),
            Ok("install bundle successfully.\n\n__HAPX_INSTALL_STATUS__ 0 0\n".to_owned()),
            // `hdc shell aa start` answers on stdout; the device echo is not a
            // hapx result, so the silent channel drops it on success.
            Ok("start ability successfully.\n".to_owned()),
        ]);

        execute_deployment(&context(), &install, &launch, &executor).unwrap();

        assert_eq!(
            executor.invocations.borrow().last(),
            Some(&Invocation::Silent(launch.start.clone()))
        );
    }

    #[test]
    fn install_failure_prevents_ability_start_and_keeps_cleanup() {
        let (install, launch) = plans();
        let executor = RecordingExecutor::with_results([
            Ok(String::new()),
            Err(anyhow!("upload failed")),
            Ok(String::new()),
        ]);

        let error = execute_deployment(&context(), &install, &launch, &executor).unwrap_err();

        assert_eq!(error.to_string(), "upload failed");
        assert!(
            !executor
                .invocations
                .borrow()
                .contains(&Invocation::Silent(launch.start))
        );
        assert_eq!(executor.invocations.borrow().len(), 3);
    }

    #[test]
    fn ability_start_failure_surfaces_the_tool_diagnostic() {
        let (install, launch) = plans();
        let executor = RecordingExecutor::with_results([
            Ok(String::new()),
            Ok(String::new()),
            Ok("install bundle successfully.\n\n__HAPX_INSTALL_STATUS__ 0 0\n".to_owned()),
            Err(anyhow!("start ability failed: ability not found")),
        ]);

        let error = execute_deployment(&context(), &install, &launch, &executor).unwrap_err();

        assert!(error.to_string().contains("ability not found"), "{error}");
    }

    #[test]
    fn missing_pid_prevents_replacing_the_process_with_hilog() {
        let executor = RecordingExecutor::with_results([Ok("application not found\n".to_owned())]);

        let error = follow_logs(
            &context(),
            std::path::Path::new("/sdk/hdc"),
            "device-1",
            "com.example.app",
            &executor,
        )
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("no running process found for bundle 'com.example.app'")
        );
        assert_eq!(executor.invocations.borrow().len(), 1);
        assert!(matches!(
            executor.invocations.borrow().first(),
            Some(Invocation::Capture(_))
        ));
    }

    #[test]
    fn hilog_replace_failure_is_propagated() {
        let executor = RecordingExecutor::with_results([
            Ok("4321\n".to_owned()),
            Err(anyhow!("hilog failed")),
        ]);

        let error = follow_logs(
            &context(),
            std::path::Path::new("/sdk/hdc"),
            "device-1",
            "com.example.app",
            &executor,
        )
        .unwrap_err();

        assert_eq!(error.to_string(), "hilog failed");
    }
}
