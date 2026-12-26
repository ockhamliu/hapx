use anyhow::{Context as _, Result};
use clap::Args;
use clap_complete::ArgValueCompleter;

use super::device::complete_devices;
use crate::project::selection::complete_modules;
use crate::{
    context::Context,
    output::{self, Status},
    process::{self, CommandExecutor, CommandSpec},
    project::Project,
};

pub fn handle(args: UninstallArgs, context: &Context) -> Result<()> {
    let bundle = match args.bundle_name {
        Some(bundle) => bundle,
        None => Project::discover(&context.cwd)?
            .bundle_name
            .context("bundleName is missing from AppScope/app.json5")?,
    };
    let toolchain = context.toolchain()?;
    let serial = crate::device::selected_serial(context, &toolchain.hdc(), args.device.as_deref())?;

    let plan = uninstall_plan(
        &toolchain.hdc(),
        &serial,
        &bundle,
        &args.modules,
        args.keep_data,
    );
    execute_uninstall_plan(context, &plan, &process::SystemCommandExecutor)?;

    let target = if args.modules.is_empty() {
        format!("{bundle} from {serial}")
    } else {
        format!(
            "modules {} from {bundle} on {serial}",
            args.modules.join(", ")
        )
    };
    output::status(context, Status::Removed, target);
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct UninstallStep {
    module: Option<String>,
    command: CommandSpec,
}

fn uninstall_plan(
    hdc: &std::path::Path,
    serial: &str,
    bundle: &str,
    modules: &[String],
    keep_data: bool,
) -> Vec<UninstallStep> {
    let modules = if modules.is_empty() {
        vec![None]
    } else {
        modules.iter().cloned().map(Some).collect()
    };
    modules
        .into_iter()
        .map(|module| UninstallStep {
            command: crate::device::apply_server_reuse(
                &CommandSpec::new(hdc).args(uninstall_args(
                    serial,
                    bundle,
                    module.as_deref(),
                    keep_data,
                )),
            ),
            module,
        })
        .collect()
}

fn execute_uninstall_plan(
    context: &Context,
    plan: &[UninstallStep],
    executor: &impl CommandExecutor,
) -> Result<()> {
    for step in plan {
        let result = executor.capture(context, &step.command).map(|_| ());
        if let Some(module) = &step.module {
            result.with_context(|| format!("failed to uninstall module '{module}'"))?;
        } else {
            result?;
        }
    }
    Ok(())
}

fn uninstall_args(
    serial: &str,
    bundle: &str,
    module: Option<&str>,
    keep_data: bool,
) -> Vec<String> {
    let mut args = vec![
        "-t".to_owned(),
        serial.to_owned(),
        "shell".to_owned(),
        "bm".to_owned(),
        "uninstall".to_owned(),
        "-n".to_owned(),
        bundle.to_owned(),
    ];
    if let Some(module) = module {
        args.extend(["-m".to_owned(), module.to_owned()]);
    }
    if keep_data {
        args.push("-k".to_owned());
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, path::PathBuf};

    struct RecordingExecutor {
        commands: RefCell<Vec<CommandSpec>>,
        fail_at: Option<usize>,
    }

    impl RecordingExecutor {
        fn succeeding() -> Self {
            Self {
                commands: RefCell::new(Vec::new()),
                fail_at: None,
            }
        }
    }

    impl CommandExecutor for RecordingExecutor {
        fn run(&self, _context: &Context, _spec: &CommandSpec) -> Result<()> {
            unreachable!("uninstall only captures hdc output")
        }

        fn capture(&self, _context: &Context, spec: &CommandSpec) -> Result<String> {
            let index = self.commands.borrow().len();
            self.commands.borrow_mut().push(spec.clone());
            if self.fail_at == Some(index) {
                anyhow::bail!("fixture failure");
            }
            Ok(String::new())
        }

        fn replace(&self, _context: &Context, _spec: &CommandSpec) -> Result<()> {
            unreachable!("uninstall only captures hdc output")
        }
    }

    fn context() -> Context {
        Context {
            verbose: false,
            quiet: true,
            requested_toolchain: None,
            cwd: PathBuf::from("/workspace"),
            proxy: Default::default(),
            http: Default::default(),
            language_mode: None,
        }
    }

    #[test]
    fn builds_whole_application_uninstall_command() {
        assert_eq!(
            uninstall_args("device-1", "com.example.demo", None, false),
            [
                "-t",
                "device-1",
                "shell",
                "bm",
                "uninstall",
                "-n",
                "com.example.demo"
            ]
        );
    }

    #[test]
    fn builds_module_uninstall_command_with_preserved_data() {
        assert_eq!(
            uninstall_args("device-1", "com.example.demo", Some("feature"), true),
            [
                "-t",
                "device-1",
                "shell",
                "bm",
                "uninstall",
                "-n",
                "com.example.demo",
                "-m",
                "feature",
                "-k"
            ]
        );
    }

    #[test]
    fn uninstall_plan_creates_one_whole_application_step_when_modules_are_empty() {
        let plan = uninstall_plan(
            std::path::Path::new("/tools/hdc"),
            "device-1",
            "com.example.demo",
            &[],
            false,
        );

        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].module, None);
        assert_eq!(plan[0].command.program, PathBuf::from("/tools/hdc"));
        assert_eq!(plan[0].command.args[0], "-t");
    }

    #[test]
    fn uninstall_plan_creates_an_ordered_step_for_each_module() {
        let modules = ["entry".to_owned(), "feature".to_owned()];
        let plan = uninstall_plan(
            std::path::Path::new("/tools/hdc"),
            "device-1",
            "com.example.demo",
            &modules,
            true,
        );

        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].module.as_deref(), Some("entry"));
        assert_eq!(plan[1].module.as_deref(), Some("feature"));
        assert_eq!(
            plan[0].command.args.last().and_then(|value| value.to_str()),
            Some("-k")
        );
    }

    #[test]
    fn uninstall_execution_runs_every_step_in_order() {
        let modules = ["entry".to_owned(), "feature".to_owned()];
        let plan = uninstall_plan(
            std::path::Path::new("/tools/hdc"),
            "device-1",
            "com.example.demo",
            &modules,
            false,
        );
        let executor = RecordingExecutor::succeeding();

        execute_uninstall_plan(&context(), &plan, &executor).unwrap();

        assert_eq!(
            *executor.commands.borrow(),
            plan.iter()
                .map(|step| step.command.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn uninstall_execution_stops_and_identifies_the_failed_module() {
        let modules = [
            "entry".to_owned(),
            "feature".to_owned(),
            "shared".to_owned(),
        ];
        let plan = uninstall_plan(
            std::path::Path::new("/tools/hdc"),
            "device-1",
            "com.example.demo",
            &modules,
            false,
        );
        let executor = RecordingExecutor {
            commands: RefCell::new(Vec::new()),
            fail_at: Some(1),
        };

        let error = execute_uninstall_plan(&context(), &plan, &executor).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("failed to uninstall module 'feature'")
        );
        assert_eq!(executor.commands.borrow().len(), 2);
    }
}

#[derive(Args, Debug)]
pub struct UninstallArgs {
    /// Bundle name; inferred from AppScope/app.json5 when omitted
    #[arg(value_name = "BUNDLE_NAME")]
    pub bundle_name: Option<String>,
    /// Modules to uninstall; uninstalls the entire application when omitted
    #[arg(long, num_args = 1.., add = ArgValueCompleter::new(complete_modules))]
    pub modules: Vec<String>,
    /// Target device name or serial
    #[arg(long, add = ArgValueCompleter::new(complete_devices))]
    pub device: Option<String>,
    /// Preserve application data
    #[arg(short = 'k', long)]
    pub keep_data: bool,
}
