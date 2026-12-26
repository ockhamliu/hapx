use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, bail, ensure};
use clap::Args;
use clap_complete::ArgValueCompleter;

use super::device::complete_devices;
use crate::{
    context::Context,
    output::{self, Status},
    prepare::DependencyArgs,
    process,
    project::{
        Project,
        ide_selection::IdeArgs,
        selection::{ProjectSelection, SelectionArgs, SelectionSource},
    },
    toolchain::Toolchain,
};

// HDC's local status describes the shell transport and may be zero even when
// the remote install or cleanup failed, so the script returns explicit codes.
const INSTALL_STATUS: &str = "__HAPX_INSTALL_STATUS__";

/// The module specs `install_specs` should validate.
///
/// An explicit CLI list and the IDE's module set are complete selections; the
/// implicit project rule keeps its existing working-directory / single
/// installable-module inference (an empty list).
fn requested_modules(
    project: &Project,
    selection: &ProjectSelection,
    cwd: &Path,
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

pub fn handle(args: InstallArgs, context: &Context) -> Result<()> {
    let project = Project::discover(&context.cwd)?;
    let selection = ProjectSelection::resolve_with_ide(
        &project,
        &args.selection,
        &context.cwd,
        args.ide.use_ide,
    )?;
    let requested = requested_modules(&project, &selection, &context.cwd)?;
    let specs = project.install_specs(&requested, &context.cwd)?;
    // The build, artifact lookup and deployment all use the same product,
    // build mode and modules, including with --skip-build.
    let selection = selection.narrowed(&project, &specs, &context.cwd)?;
    // The build stage reports the selection when it runs; --skip-build does
    // not, so report the same effective selection here for --verbose.
    if context.verbose && args.skip_build {
        for line in selection.describe() {
            output::detail(context, line);
        }
    }
    let toolchain = context.toolchain()?;
    if !args.skip_build {
        super::build::build_project(&project, &toolchain, &selection, &args.dependency, context)?;
    }
    let serial = crate::device::selected_serial(context, &toolchain.hdc(), args.device.as_deref())?;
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
    install_artifacts(context, &toolchain, &serial, &artifacts)?;
    output::status(
        context,
        Status::Installed,
        format_args!(
            "{} on {}",
            project.bundle_name.as_deref().unwrap_or("Application"),
            serial
        ),
    );
    Ok(())
}

pub(crate) fn install_artifacts(
    context: &Context,
    toolchain: &Toolchain,
    serial: &str,
    artifacts: &[PathBuf],
) -> Result<()> {
    let remote = format!("/data/local/tmp/hapx-{}", std::process::id());
    let plan = install_plan(&toolchain.hdc(), serial, artifacts, &remote)?;
    execute_install_plan(context, &plan, &process::SystemCommandExecutor)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct InstallPlan {
    uploads: Vec<process::CommandSpec>,
    install: process::CommandSpec,
    cleanup: process::CommandSpec,
}

pub(super) fn install_plan(
    hdc: &Path,
    serial: &str,
    artifacts: &[PathBuf],
    remote: &str,
) -> Result<InstallPlan> {
    let mut names = BTreeMap::new();
    for artifact in artifacts {
        let name = artifact
            .file_name()
            .context("build artifact path has no file name")?;
        if let Some(existing) = names.insert(name, artifact) {
            bail!(
                "build artifacts {} and {} have the same file name and cannot be batch-installed from one directory",
                existing.display(),
                artifact.display()
            );
        }
    }
    let uploads = artifacts
        .iter()
        .map(|artifact| {
            let remote = remote_path(remote, artifact);
            crate::device::apply_server_reuse(&process::CommandSpec::new(hdc).args([
                std::ffi::OsString::from("-t"),
                std::ffi::OsString::from(serial),
                std::ffi::OsString::from("file"),
                std::ffi::OsString::from("send"),
                artifact.as_os_str().to_owned(),
                std::ffi::OsString::from(remote),
            ]))
        })
        .collect();
    let remote_paths = artifacts
        .iter()
        .map(|artifact| remote_path(remote, artifact))
        .collect::<Vec<_>>();
    let quoted_paths = remote_paths
        .iter()
        .map(|path| shell_quote(path))
        .collect::<Vec<_>>()
        .join(" ");
    let install = crate::device::apply_server_reuse(&process::CommandSpec::new(hdc).args([
        "-t",
        serial,
        "shell",
        &install_shell_script(&quoted_paths),
    ]));
    let cleanup = crate::device::apply_server_reuse(&process::CommandSpec::new(hdc).args([
        "-t",
        serial,
        "shell",
        &format!("rm -f {quoted_paths}"),
    ]));
    Ok(InstallPlan {
        uploads,
        install,
        cleanup,
    })
}

pub(super) fn execute_install_plan(
    context: &Context,
    plan: &InstallPlan,
    executor: &impl process::CommandExecutor,
) -> Result<()> {
    for upload in &plan.uploads {
        if let Err(error) = executor.run_silently(context, upload) {
            let _ = executor.capture(context, &plan.cleanup);
            return Err(error);
        }
    }
    let output = executor.capture(context, &plan.install);
    let result = output.and_then(|output| validate_install_execution(&output));
    if result.is_err() {
        let _ = executor.capture(context, &plan.cleanup);
    }
    result
}

fn remote_path(prefix: &str, artifact: &Path) -> String {
    let name = artifact
        .file_name()
        .expect("install artifacts were validated to have file names")
        .to_string_lossy();
    format!("{prefix}-{name}")
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn install_shell_script(quoted_paths: &str) -> String {
    format!(
        "bm install -p {quoted_paths}; hapx_install=$?; \
         rm -f {quoted_paths}; hapx_cleanup=$?; \
         printf '\\n{INSTALL_STATUS} %s %s\\n' \"$hapx_install\" \"$hapx_cleanup\"; exit 0"
    )
}

fn validate_install_execution(output: &str) -> Result<()> {
    let (install_output, after_status) = output
        .rsplit_once(INSTALL_STATUS)
        .with_context(|| format!("install command did not return the {INSTALL_STATUS} status"))?;
    let (install_status, cleanup_status) =
        after_status.trim().split_once(' ').with_context(|| {
            format!("install command returned an incomplete {INSTALL_STATUS} status")
        })?;
    let install_status = install_status
        .parse::<i32>()
        .with_context(|| format!("install command returned an invalid {INSTALL_STATUS} status"))?;
    let cleanup_status = cleanup_status
        .parse::<i32>()
        .with_context(|| format!("install command returned an invalid {INSTALL_STATUS} status"))?;
    if install_status != 0 {
        let diagnostic = install_output.trim();
        bail!(
            "bundle installation failed with status {install_status}: {}",
            if diagnostic.is_empty() {
                "bundle manager returned no diagnostic"
            } else {
                diagnostic
            }
        );
    }
    validate_install_output(install_output)?;
    if cleanup_status != 0 {
        bail!("failed to clean remote install files with status {cleanup_status}");
    }
    Ok(())
}

fn validate_install_output(output: &str) -> Result<()> {
    let normalized = output.trim();
    ensure!(
        normalized
            .to_ascii_lowercase()
            .contains("install bundle successfully"),
        "bundle installation failed: {}",
        if normalized.is_empty() {
            "bundle manager returned no success confirmation"
        } else {
            normalized
        }
    );
    Ok(())
}

#[derive(Args, Debug)]
#[command(mut_arg("modules", |arg| arg
    .help("Modules to install, as module or module@target; inferred from the current directory, or from the only installable module at the project root")
    .long_help("Modules to install, as module or module@target. Repeated flags and comma-separated lists are accepted. When omitted, the module containing the working directory is selected, otherwise the only installable module at the project root (entry, feature or shared). Several candidates, no candidate, or an unclassifiable manifest fail instead of guessing. A module with no installable artifact cannot be deployed.")))]
pub struct InstallArgs {
    #[command(flatten)]
    pub selection: SelectionArgs,
    #[command(flatten)]
    pub dependency: DependencyArgs,
    #[command(flatten)]
    pub ide: IdeArgs,
    /// Target device name or serial
    #[arg(long, add = ArgValueCompleter::new(complete_devices), help_heading = "Device and run")]
    pub device: Option<String>,
    /// Install existing artifacts without building first
    ///
    /// Without this flag the command runs the shared preparation and build
    /// before uploading, so a failed build never reaches the device. With it,
    /// the existing artifacts of the selected product and modules are deployed;
    /// missing output metadata still requires rebuilding. The temporary remote
    /// directory is always cleaned up, including after a failed upload or
    /// install.
    #[arg(long, help_heading = "Device and run")]
    pub skip_build: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{context::Context, process::CommandExecutor};
    use anyhow::anyhow;
    use std::{cell::RefCell, collections::VecDeque};

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Invocation {
        Silent(process::CommandSpec),
        Capture(process::CommandSpec),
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

    impl CommandExecutor for RecordingExecutor {
        fn run(&self, _context: &Context, _spec: &process::CommandSpec) -> Result<()> {
            unreachable!("no install step may inherit a tool's output")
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

        fn replace(&self, _context: &Context, _spec: &process::CommandSpec) -> Result<()> {
            unreachable!("install never replaces the current process")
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

    fn args(spec: &process::CommandSpec) -> Vec<String> {
        spec.args
            .iter()
            .map(|value| value.to_string_lossy().into_owned())
            .collect()
    }

    fn install_output(logs: &str, install_status: i32, cleanup_status: i32) -> String {
        format!("{logs}\n{INSTALL_STATUS} {install_status} {cleanup_status}\n")
    }

    fn plan() -> InstallPlan {
        install_plan(
            Path::new("/sdk/hdc"),
            "device-1",
            &[
                PathBuf::from("/outputs/entry.hap"),
                PathBuf::from("/dependencies/shared.hsp"),
            ],
            "/data/local/tmp/hapx-test",
        )
        .unwrap()
    }

    #[test]
    fn ambiguous_module_selection_fails_before_toolchain_device_or_build_work() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("build-profile.json5"),
            "{ app: { buildModeSet: [{ name: 'debug' }, { name: 'release' }] }, modules: [{ name: 'entry' }, { name: 'detail' }] }",
        )
        .unwrap();
        for module in ["entry", "detail"] {
            let manifest = directory.path().join(module).join("src/main/module.json5");
            std::fs::create_dir_all(manifest.parent().unwrap()).unwrap();
            std::fs::write(manifest, "{ module: { type: 'entry' } }").unwrap();
        }
        let context = Context {
            verbose: false,
            quiet: true,
            requested_toolchain: None,
            cwd: directory.path().to_path_buf(),
            proxy: Default::default(),
            http: Default::default(),
            language_mode: None,
        };

        let error = handle(
            InstallArgs {
                selection: SelectionArgs {
                    product: Some("default".to_owned()),
                    modules: Vec::new(),
                    build_mode: Some("debug".to_owned()),
                },
                dependency: DependencyArgs::default(),
                ide: IdeArgs::default(),
                device: None,
                skip_build: true,
            },
            &context,
        )
        .unwrap_err()
        .to_string();

        // Reporting the selection error proves no toolchain, device or build command ran.
        assert!(error.contains("multiple installable modules"));
        assert!(error.contains("entry, detail"));
        assert!(error.contains("--modules"));
    }

    #[test]
    fn install_plan_uploads_unique_files_and_folds_install_cleanup_into_one_call() {
        let plan = plan();

        assert_eq!(
            args(&plan.uploads[0]),
            [
                "-t",
                "device-1",
                "file",
                "send",
                "/outputs/entry.hap",
                "/data/local/tmp/hapx-test-entry.hap"
            ]
        );
        assert_eq!(
            args(&plan.uploads[1]),
            [
                "-t",
                "device-1",
                "file",
                "send",
                "/dependencies/shared.hsp",
                "/data/local/tmp/hapx-test-shared.hsp"
            ]
        );
        let install = args(&plan.install);
        assert_eq!(install[..3], ["-t", "device-1", "shell"]);
        assert!(install[3].contains("bm install -p"));
        assert!(install[3].contains("/data/local/tmp/hapx-test-entry.hap"));
        assert!(install[3].contains("/data/local/tmp/hapx-test-shared.hsp"));
        assert!(install[3].contains("rm -f"));
        assert!(install[3].contains(INSTALL_STATUS));
        assert!(install[3].ends_with("exit 0"));
        assert!(args(&plan.cleanup)[3].starts_with("rm -f"));
    }

    #[test]
    fn remote_paths_are_shell_quoted_without_changing_filenames() {
        assert_eq!(shell_quote("plain.hap"), "'plain.hap'");
        assert_eq!(shell_quote("a'b.hap"), "'a'\\''b.hap'");
    }

    #[cfg(unix)]
    #[test]
    fn install_shell_reports_statuses_even_when_hdc_returns_success() {
        use std::{fs, os::unix::fs::PermissionsExt as _};

        let directory = tempfile::tempdir().unwrap();
        let bin = directory.path().join("bin");
        fs::create_dir(&bin).unwrap();
        for (name, body) in [
            (
                "bm",
                "#!/bin/sh\nif [ \"$HAPX_BM_STATUS\" -eq 0 ]; then printf '%s\\n' 'install bundle successfully.'; fi\nexit \"$HAPX_BM_STATUS\"\n",
            ),
            (
                "rm",
                "#!/bin/sh\nprintf '%s\\n' \"$HAPX_RM_STATUS\" >/dev/null\nexit \"$HAPX_RM_STATUS\"\n",
            ),
        ] {
            let path = bin.join(name);
            fs::write(&path, body).unwrap();
            let mut permissions = fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(path, permissions).unwrap();
        }
        let run = |install_status: &str, cleanup_status: &str| {
            let output = std::process::Command::new("/bin/sh")
                .args(["-c", &install_shell_script("'artifact.hap'")])
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .env("HAPX_BM_STATUS", install_status)
                .env("HAPX_RM_STATUS", cleanup_status)
                .output()
                .unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout).unwrap()
        };
        validate_install_execution(&run("0", "0")).unwrap();
        let cleanup_failure = validate_install_execution(&run("0", "7"))
            .unwrap_err()
            .to_string();
        assert!(cleanup_failure.contains("status 7"));

        let install_failure = validate_install_execution(&run("3", "7"))
            .unwrap_err()
            .to_string();
        assert!(install_failure.contains("status 3"));
        assert!(!install_failure.contains("status 7"));
    }

    #[test]
    fn successful_install_runs_uploads_then_one_install_cleanup_call() {
        let plan = plan();
        let executor = RecordingExecutor::with_results([
            Ok(String::new()),
            Ok(String::new()),
            Ok(install_output("install bundle successfully.", 0, 0)),
        ]);

        execute_install_plan(&context(), &plan, &executor).unwrap();

        assert_eq!(
            *executor.invocations.borrow(),
            [
                Invocation::Silent(plan.uploads[0].clone()),
                Invocation::Silent(plan.uploads[1].clone()),
                Invocation::Capture(plan.install.clone()),
            ]
        );
    }

    #[test]
    fn single_artifact_install_uses_exactly_upload_and_install_calls() {
        let plan = install_plan(
            Path::new("/sdk/hdc"),
            "device-1",
            &[PathBuf::from("/outputs/entry.hap")],
            "/data/local/tmp/hapx-test",
        )
        .unwrap();
        let executor = RecordingExecutor::with_results([
            Ok(String::new()),
            Ok(install_output("install bundle successfully.", 0, 0)),
        ]);

        execute_install_plan(&context(), &plan, &executor).unwrap();

        assert_eq!(
            *executor.invocations.borrow(),
            [
                Invocation::Silent(plan.uploads[0].clone()),
                Invocation::Capture(plan.install.clone()),
            ]
        );
    }

    #[test]
    fn upload_progress_lines_are_consumed_silently() {
        let plan = plan();
        // The tool reports its transfer progress on stdout; a successful upload
        // consumes it through the silent channel, so it never becomes the
        // caller's result nor a captured value a caller could print.
        let progress =
            "FileTransfer finish, Size:17523, File count = 1, time:6ms rate:2920.50kB/s\r";
        let executor = RecordingExecutor::with_results([
            Ok(progress.to_owned()),
            Ok(progress.to_owned()),
            Ok(install_output("install bundle successfully.", 0, 0)),
        ]);

        execute_install_plan(&context(), &plan, &executor).unwrap();

        let invocations = executor.invocations.borrow();
        assert!(invocations.contains(&Invocation::Silent(plan.uploads[0].clone())));
        assert!(invocations.contains(&Invocation::Silent(plan.uploads[1].clone())));
        assert!(!invocations.iter().any(|invocation| matches!(
            invocation,
            Invocation::Capture(spec)
                if spec == &plan.uploads[0] || spec == &plan.uploads[1]
        )));
    }

    #[test]
    fn upload_failure_stops_install_but_still_cleans_remote_directory() {
        let plan = plan();
        let executor = RecordingExecutor::with_results([
            Ok(String::new()),
            Err(anyhow!("upload failed")),
            Ok(String::new()),
        ]);

        let error = execute_install_plan(&context(), &plan, &executor).unwrap_err();

        assert_eq!(error.to_string(), "upload failed");
        assert_eq!(
            *executor.invocations.borrow(),
            [
                Invocation::Silent(plan.uploads[0].clone()),
                Invocation::Silent(plan.uploads[1].clone()),
                Invocation::Capture(plan.cleanup.clone()),
            ]
        );
    }

    #[test]
    fn duplicate_artifact_names_are_rejected_before_upload() {
        let error = install_plan(
            Path::new("/sdk/hdc"),
            "device-1",
            &[
                PathBuf::from("/entry/app.hap"),
                PathBuf::from("/feature/app.hap"),
            ],
            "/data/local/tmp/hapx-test",
        )
        .unwrap_err();

        assert!(error.to_string().contains("same file name"));
        assert!(error.to_string().contains("/entry/app.hap"));
        assert!(error.to_string().contains("/feature/app.hap"));
    }

    #[test]
    fn artifact_without_a_file_name_is_rejected() {
        let error = install_plan(
            Path::new("/sdk/hdc"),
            "device-1",
            &[PathBuf::from("/")],
            "/data/local/tmp/hapx-test",
        )
        .unwrap_err();

        assert!(error.to_string().contains("has no file name"));
    }

    #[test]
    fn cleanup_failure_after_upload_failure_does_not_hide_the_primary_error() {
        let plan = plan();
        let executor = RecordingExecutor::with_results([
            Err(anyhow!("upload failed")),
            Err(anyhow!("rm failed")),
        ]);

        let error = execute_install_plan(&context(), &plan, &executor).unwrap_err();

        assert_eq!(error.to_string(), "upload failed");
    }

    #[test]
    fn install_failure_is_primary_and_triggers_a_cleanup_retry() {
        let plan = plan();
        let executor = RecordingExecutor::with_results([
            Ok(String::new()),
            Ok(String::new()),
            Err(anyhow!("install failed")),
            Ok(String::new()),
        ]);

        let error = execute_install_plan(&context(), &plan, &executor).unwrap_err();

        assert_eq!(error.to_string(), "install failed");
        assert_eq!(
            executor.invocations.borrow().last(),
            Some(&Invocation::Capture(plan.cleanup))
        );
    }

    #[test]
    fn zero_exit_status_with_bundle_manager_error_is_reported_and_cleanup_retried() {
        let plan = plan();
        let executor = RecordingExecutor::with_results([
            Ok(String::new()),
            Ok(String::new()),
            Ok(install_output(
                "error: failed to install bundle.\ncode:9568269\nerror: install file path invalid.",
                1,
                0,
            )),
            Ok(String::new()),
        ]);

        let error = execute_install_plan(&context(), &plan, &executor).unwrap_err();

        let message = error.to_string();
        assert!(message.contains("bundle installation failed"));
        assert!(message.contains("code:9568269"));
        assert!(message.contains("install file path invalid"));
        assert_eq!(
            executor.invocations.borrow().last(),
            Some(&Invocation::Capture(plan.cleanup))
        );
    }

    #[test]
    fn missing_bundle_manager_success_confirmation_is_an_error() {
        for output in ["", "unexpected output"] {
            let error = validate_install_output(output).unwrap_err().to_string();
            assert!(error.contains("bundle installation failed"));
        }
        validate_install_output("Install Bundle Successfully.\r\n").unwrap();
    }
}
