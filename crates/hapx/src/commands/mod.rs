pub(crate) mod agent;
pub(crate) mod build;
pub(crate) mod check;
pub(crate) mod clean;
pub(crate) mod code;
pub(crate) mod config;
#[cfg(debug_assertions)]
pub(crate) mod debug;
pub(crate) mod device;
pub(crate) mod doc;
pub(crate) mod emulator;
pub(crate) mod exec;
pub(crate) mod fmt;
pub(crate) mod install;
pub(crate) mod lint;
pub(crate) mod metadata;
pub(crate) mod new;
pub(crate) mod run;
pub(crate) mod self_command;
pub(crate) mod serve;
pub(crate) mod shellenv;
pub(crate) mod sync;
pub(crate) mod template;
pub(crate) mod toolchain;
pub(crate) mod ui;
pub(crate) mod uninstall;

use anyhow::Result;

use crate::{
    cli::Command, context::Context, output::UsageError, project::Project, project_lock::ProjectLock,
};

/// Run one command, recording it as the report's business stage.
///
/// The stage is the stable subcommand identifier (`command:build`), never its
/// arguments, and it is the parent of every external tool span. When capture is
/// off `begin_stage` returns `None` and this adds one branch, not one thread.
pub fn dispatch(command: Command, context: &Context) -> Result<()> {
    let stage = crate::perf::begin_stage(stage_name(&command));
    let result = dispatch_command(command, context);
    crate::perf::end_stage(stage, result.is_ok());
    result
}

fn dispatch_command(command: Command, context: &Context) -> Result<()> {
    let _project_lock = match &command {
        Command::Build(_)
        | Command::Sync(_)
        | Command::Clean
        | Command::Run(_)
        | Command::Install(_) => {
            let project = Project::discover(&context.cwd)
                .map_err(|error| UsageError(format!("{error:#}")))?;
            Some(ProjectLock::acquire(&project.root, context.quiet)?)
        }
        _ => None,
    };

    match command {
        Command::Build(args) => build::handle(args, context),
        Command::Sync(args) => sync::handle(args, context),
        Command::Check(args) => check::handle(args, context),
        Command::Code(args) => code::handle(args, context),
        Command::Clean => clean::handle(context),
        Command::Config(args) => config::handle(args, context),
        Command::SelfManagement(args) => self_command::handle(args, context),
        Command::Run(args) => run::handle(args, context),
        Command::Install(args) => install::handle(args, context),
        Command::Uninstall(args) => uninstall::handle(args, context),
        Command::Device(args) => device::device(args, context),
        Command::Emulator(args) => emulator::handle(args, context),
        Command::Ui(args) => ui::handle(args, context),
        Command::Toolchain(args) => toolchain::handle(args, context),
        Command::Exec(args) => exec::handle(args, context),
        Command::Fmt(args) => fmt::handle(args, context),
        Command::New(args) => new::handle(args, context),
        Command::Template(args) => template::handle(args),
        Command::Agent(args) => agent::handle(args, context),
        Command::Lint(args) => lint::handle(args, context),
        Command::Metadata(args) => metadata::handle(args, context),
        Command::Doc(args) => doc::handle(args, context),
        Command::Serve(args) => serve::handle(args, context),
        Command::Shellenv(args) => shellenv::handle(args, context),
        #[cfg(debug_assertions)]
        Command::Debug(args) => debug::handle(args, context),
    }
}

/// The stable stage name of one parsed subcommand.
///
/// A fixed table rather than `Debug`: the report's stage names are a documented
/// vocabulary a reader can match on, and a derived name would change with the
/// argument types.
fn stage_name(command: &Command) -> &'static str {
    match command {
        Command::Build(_) => "command:build",
        Command::Sync(_) => "command:sync",
        Command::Check(_) => "command:check",
        Command::Code(_) => "command:code",
        Command::Clean => "command:clean",
        Command::Config(_) => "command:config",
        Command::SelfManagement(_) => "command:self",
        Command::Run(_) => "command:run",
        Command::Install(_) => "command:install",
        Command::Uninstall(_) => "command:uninstall",
        Command::Device(_) => "command:device",
        Command::Emulator(_) => "command:emulator",
        Command::Ui(_) => "command:ui",
        Command::Toolchain(_) => "command:toolchain",
        Command::Exec(_) => "command:exec",
        Command::Fmt(_) => "command:fmt",
        Command::New(_) => "command:new",
        Command::Template(_) => "command:template",
        Command::Agent(_) => "command:agent",
        Command::Lint(_) => "command:lint",
        Command::Metadata(_) => "command:metadata",
        Command::Doc(_) => "command:doc",
        Command::Serve(_) => "command:serve",
        Command::Shellenv(_) => "command:shellenv",
        #[cfg(debug_assertions)]
        Command::Debug(_) => "command:debug",
    }
}
