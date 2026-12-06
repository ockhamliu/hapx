mod component;
mod refresh;
mod registry;
mod selection;

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

use anyhow::{Result, bail};
use clap::{Args, Subcommand, ValueEnum};
use clap_complete::{ArgValueCompleter, CompletionCandidate};

use crate::{
    cli::JsonArgs,
    completion::complete,
    context::Context,
    output::{self, Status},
    toolchain::ToolchainStore,
};

use component::component;
use refresh::refresh;
use registry::{TOOLCHAIN_VIEW_FIELDS, render_toolchain_list, render_toolchains};
use selection::{
    CURRENT_FIELDS, current_json, effective_save_scope, project_layer_selection, render_current,
    save_selection, selection_source,
};

/// The user configuration schema version the binary reads and writes.
///
/// Re-exported for the read-only identity surface (`hapx self version`) so the
/// value has one owner: [`crate::toolchain`] validates it on both read and
/// write, and nothing else restates the number.
pub(crate) const HOME_CONFIG_SCHEMA_VERSION: i64 = crate::toolchain::HOME_CONFIG_SCHEMA_VERSION;

/// Completion for the global `--toolchain <NAME>` selection: every selectable
/// full name plus the legal `default` link name. This is exactly the set the
/// shared resolver accepts, so what the shell offers cannot drift from what
/// execution resolves. Typed text only narrows the candidates; it never selects.
pub(crate) fn complete_toolchains(current: &OsStr) -> Vec<CompletionCandidate> {
    let values = ToolchainStore::open()
        .and_then(|store| store.selectable_names())
        .unwrap_or_default();
    complete(current, values)
}

/// Completion for the management subcommands' independent `NAME-OR-PREFIX`
/// interface, which resolves through [`ToolchainStore::find`] and therefore only
/// accepts registrations: `default` is a selection alias, not something `view`,
/// `unlink`, `use`, `default` or `refresh` can resolve.
pub(crate) fn complete_registrations(current: &OsStr) -> Vec<CompletionCandidate> {
    let values = ToolchainStore::open()
        .and_then(|store| store.names())
        .unwrap_or_default();
    complete(current, values)
}

pub fn handle(args: ToolchainArgs, context: &Context) -> Result<()> {
    let store = ToolchainStore::open()?;
    match args.command {
        ToolchainCommand::Link(args) => {
            let mut roots = args.root;
            if let Some(scan) = args.scan {
                roots.extend(crate::toolchain::scan_installations(&scan)?);
            }
            if roots.is_empty() {
                bail!("provide at least one root or --scan <DIR>");
            }
            for root in roots {
                let toolchain = store.link(&root, args.replace, args.dry_run)?;
                output::status(
                    context,
                    if args.dry_run {
                        Status::Checking
                    } else {
                        Status::Linked
                    },
                    format_args!(
                        "toolchain {} -> {}{}",
                        toolchain.name,
                        toolchain.registration_root().display(),
                        if args.dry_run { " (dry run)" } else { "" }
                    ),
                );
            }
            Ok(())
        }
        ToolchainCommand::Unlink(args) => {
            let tc = store.unlink(&args.name_or_prefix, args.dry_run)?;
            if args.dry_run {
                output::status(
                    context,
                    Status::Checking,
                    format_args!("unlink toolchain {} (dry run)", tc.name),
                );
            } else {
                output::status(
                    context,
                    Status::Removed,
                    format_args!("toolchain link {}; external installation kept", tc.name),
                );
            }
            Ok(())
        }
        ToolchainCommand::List(args) => render_toolchain_list(&store.list()?, args),
        ToolchainCommand::View(args) => {
            let structured = output::JsonOutput::new(
                TOOLCHAIN_VIEW_FIELDS,
                args.json.json,
                args.json.jq,
                "toolchain view",
            )?;
            render_toolchains(&[store.find(&args.name_or_prefix)?], structured)
        }
        ToolchainCommand::Use(args) => {
            let tc = store.find(&args.prefix)?;
            save_selection(context, effective_save_scope(args.save), Some(&tc.name))?;
            output::status(context, Status::Selected, tc.name);
            Ok(())
        }
        ToolchainCommand::Unset(args) => {
            save_selection(context, effective_save_scope(args.save), None)?;
            output::status(context, Status::Removed, "toolchain selection");
            Ok(())
        }
        ToolchainCommand::Default(args) => {
            if args.unset {
                store.unset_default()?;
                output::status(context, Status::Removed, "user default toolchain");
                return Ok(());
            }
            if let Some(prefix) = args.prefix_or_name {
                let tc = store.find(&prefix)?;
                store.set_default(&tc.name)?;
                output::status(
                    context,
                    Status::Selected,
                    format_args!("user default {}", tc.name),
                );
            } else if let Some(name) = store.default_name()? {
                output::result_line(name);
            } else {
                output::result_line("No user default");
            }
            Ok(())
        }
        ToolchainCommand::Current(args) => {
            let structured =
                output::JsonOutput::new(CURRENT_FIELDS, args.json, args.jq, "toolchain current")?;
            let tc = context.toolchain()?;
            let source = selection_source(context, &store)?;
            let project = ProjectPath::find(&context.cwd).ok();
            let local = match project.as_deref() {
                Some(path) => project_layer_selection(path, "config.local.toml")?,
                None => None,
            };
            let config = match project.as_deref() {
                Some(path) => project_layer_selection(path, "config.toml")?,
                None => None,
            };
            let home = crate::toolchain::home_selection(&context.cwd)?;
            let value = current_json(&tc, source, store.default_name()?, home, local, config);
            match structured {
                Some(output) => output::result(output.format(&value)?),
                None => output::result(render_current(&tc)),
            }
            Ok(())
        }
        ToolchainCommand::Refresh(args) => refresh(&store, args, context),
        ToolchainCommand::Overrides(args) => match args.command {
            Some(OverridesCommand::Prune { dry_run }) => {
                output::status(
                    context,
                    Status::Finished,
                    format_args!(
                        "no orphaned home records{}",
                        if dry_run { " (dry run)" } else { "" }
                    ),
                );
                Ok(())
            }
            None => {
                output::result_line("No home override records");
                Ok(())
            }
        },
        ToolchainCommand::Component(args) => component(&store, args.command, context),
    }
}

struct ProjectPath;
impl ProjectPath {
    fn find(cwd: &Path) -> Result<PathBuf> {
        Ok(crate::project::Project::discover(cwd)?.root)
    }
}

#[derive(Args, Debug)]
pub struct ToolchainArgs {
    #[command(subcommand)]
    pub command: ToolchainCommand,
}
#[derive(Subcommand, Debug)]
pub enum ToolchainCommand {
    /// Register an existing IDE or CLT installation (does not copy files)
    Link(ToolchainLinkArgs),
    /// Deregister a toolchain (removes only hapx's links and directory)
    Unlink(ToolchainUnlinkArgs),
    /// List registered toolchains
    List(JsonArgs),
    /// Show one toolchain: links, name-snapshot consistency, component status
    View(ToolchainViewArgs),
    /// Select and persist a toolchain by prefix
    Use(ToolchainUseArgs),
    /// Clear a persisted toolchain selection
    Unset(ToolchainUnsetArgs),
    /// Show, set or clear the user-global default
    Default(ToolchainDefaultArgs),
    /// Print the effective toolchain name; --json includes selection details
    Current(JsonArgs),
    /// Re-probe facts, repair built-in links, and rename on drift
    Refresh(ToolchainRefreshArgs),
    /// Manage user-project selections and orphaned paths
    Overrides(OverridesArgs),
    /// Manage a registered toolchain's components (requires --toolchain NAME)
    Component(ComponentArgs),
}
#[derive(Args, Debug)]
pub struct ToolchainLinkArgs {
    /// Root paths of IDE (.app bundle or install root) or CLT installations
    #[arg(value_hint = clap::ValueHint::DirPath)]
    pub root: Vec<PathBuf>,
    /// Scan a directory for candidate installations to link
    #[arg(long, value_name = "DIR", value_hint = clap::ValueHint::DirPath)]
    pub scan: Option<PathBuf>,
    /// Replace an existing toolchain with the same auto-generated name
    #[arg(long)]
    pub replace: bool,
    /// Show what would happen without changing anything
    #[arg(long)]
    pub dry_run: bool,
}
#[derive(Args, Debug)]
pub struct ToolchainUnlinkArgs {
    /// Toolchain name (or unique prefix)
    #[arg(value_name = "NAME-OR-PREFIX", add = ArgValueCompleter::new(complete_registrations))]
    pub name_or_prefix: String,
    /// Show what would happen without changing anything
    #[arg(long)]
    pub dry_run: bool,
}
#[derive(Args, Debug)]
pub struct ToolchainViewArgs {
    /// Toolchain name (or unique prefix)
    #[arg(value_name = "NAME-OR-PREFIX", add = ArgValueCompleter::new(complete_registrations))]
    pub name_or_prefix: String,
    #[command(flatten)]
    pub json: JsonArgs,
}
#[derive(Args, Debug)]
pub struct ToolchainUseArgs {
    /// Select and persist a registered toolchain (defaults to the user-project selection)
    #[arg(add = ArgValueCompleter::new(complete_registrations))]
    pub prefix: String,
    /// Choose project-local, project-shared, or user-project storage (default: user-project)
    #[arg(
        long,
        value_name = "SCOPE",
        num_args = 0..=1,
        default_missing_value = "user-project",
        value_enum
    )]
    pub save: Option<SaveScope>,
}
#[derive(Args, Debug)]
pub struct ToolchainUnsetArgs {
    /// Clear the selected toolchain (defaults to the user-project selection)
    #[arg(
        long,
        value_name = "SCOPE",
        num_args = 0..=1,
        default_missing_value = "user-project",
        value_enum
    )]
    pub save: Option<SaveScope>,
}
#[derive(Args, Debug)]
pub struct ToolchainDefaultArgs {
    /// Segment-level prefix or full name to set as the global default
    #[arg(value_name = "PREFIX-OR-NAME", add = ArgValueCompleter::new(complete_registrations))]
    pub prefix_or_name: Option<String>,
    /// Clear the global default
    #[arg(long)]
    pub unset: bool,
}
#[derive(Args, Debug)]
pub struct ToolchainRefreshArgs {
    /// Toolchain name (or unique prefix) to refresh
    #[arg(value_name = "NAME-OR-PREFIX", add = ArgValueCompleter::new(complete_registrations))]
    pub name_or_prefix: Option<String>,
    #[command(subcommand)]
    pub command: Option<RefreshCommand>,
    /// Show what would happen without changing anything
    #[arg(long)]
    pub dry_run: bool,
}
#[derive(Subcommand, Debug)]
pub enum RefreshCommand {
    /// Refresh every registered toolchain
    All,
}
#[derive(Args, Debug)]
pub struct OverridesArgs {
    #[command(subcommand)]
    pub command: Option<OverridesCommand>,
}
#[derive(Subcommand, Debug)]
pub enum OverridesCommand {
    /// Remove orphaned home records (canonical paths that no longer exist)
    Prune {
        /// Show what would be removed without removing it
        #[arg(long)]
        dry_run: bool,
    },
}
#[derive(Args, Debug)]
pub struct ComponentArgs {
    #[command(subcommand)]
    pub command: ComponentCommand,
}
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComponentName {
    Ide,
    Clt,
    Jre,
}
impl ComponentName {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ide => "ide",
            Self::Clt => "clt",
            Self::Jre => "jre",
        }
    }
}
#[derive(Subcommand, Debug)]
pub enum ComponentCommand {
    /// List a toolchain's IDE, CLT, and JRE components
    List(JsonArgs),
    /// Show one component's path and status
    View(ComponentViewArgs),
    /// Associate an external JRE with the toolchain
    Link {
        /// Root of a JDK/JRE installation
        #[arg(value_hint = clap::ValueHint::DirPath)]
        root: PathBuf,
        /// Replace the existing jre link (after validation)
        #[arg(long)]
        replace: bool,
        /// Show what would happen without changing anything
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove a manage-able component link (never its target)
    Unlink {
        /// Component name
        #[arg(value_enum)]
        name: ComponentName,
        /// Show what would happen without changing anything
        #[arg(long)]
        dry_run: bool,
    },
    /// Report component existence and versions
    Check(ComponentCheckArgs),
}

#[derive(Args, Debug)]
pub struct ComponentViewArgs {
    /// Component name
    #[arg(value_enum)]
    pub name: ComponentName,
    #[command(flatten)]
    pub json: JsonArgs,
}

#[derive(Args, Debug)]
pub struct ComponentCheckArgs {
    /// Component name; all when omitted
    #[arg(value_enum)]
    pub name: Option<ComponentName>,
    #[command(flatten)]
    pub json: JsonArgs,
}
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveScope {
    /// User configuration keyed by the project's canonical path (default)
    #[value(alias = "home")]
    UserProject,
    /// Shared project configuration (.hapx/config.toml)
    #[value(alias = "config")]
    ProjectShared,
    /// Local project configuration (.hapx/config.local.toml)
    #[value(alias = "local-config")]
    ProjectLocal,
}
