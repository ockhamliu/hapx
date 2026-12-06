use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use clap::{Args, Subcommand, ValueEnum};

use crate::{
    context::Context,
    output::{self, Status},
    paths,
    skill::{CopyOutcome, LinkOutcome, copy_embedded_skill, link_skill, refresh_managed_skill},
};

pub fn handle(args: AgentArgs, context: &Context) -> Result<()> {
    match args.command {
        AgentCommand::Skill(args) => handle_skill(args, context),
    }
}

fn handle_skill(args: SkillArgs, context: &Context) -> Result<()> {
    match args.command {
        SkillCommand::Install(args) => {
            let home = paths::home_dir();
            let destination = install_destination(&args, &context.cwd, home.as_deref())?;
            link(&destination, args.force, context)
        }
        SkillCommand::Link(args) => {
            let destination = destination_under(&args.directory, &context.cwd);
            link(&destination, args.force, context)
        }
        SkillCommand::Copy(args) => {
            let destination = destination_under(&args.directory, &context.cwd);
            let outcome = copy_embedded_skill(&destination, args.force)?;
            let status = match outcome {
                CopyOutcome::Created => Status::Created,
                CopyOutcome::Replaced => Status::Updated,
                CopyOutcome::AlreadyCurrent => Status::Finished,
            };
            output::status(
                context,
                status,
                format_args!("hapx skill at {}", destination.display()),
            );
            Ok(())
        }
    }
}

fn link(destination: &Path, force: bool, context: &Context) -> Result<()> {
    let source = refresh_managed_skill()?;
    let outcome = link_skill(&source, destination, force)?;
    let status = match outcome {
        LinkOutcome::Created | LinkOutcome::Replaced => Status::Linked,
        LinkOutcome::AlreadyLinked => Status::Finished,
    };
    output::status(
        context,
        status,
        format_args!(
            "hapx skill {} -> {}",
            destination.display(),
            source.display()
        ),
    );
    Ok(())
}

fn install_destination(
    args: &InstallSkillArgs,
    cwd: &Path,
    home: Option<&Path>,
) -> Result<PathBuf> {
    let root = if args.project {
        cwd
    } else {
        home.context("could not determine the current user's home directory")?
    };
    Ok(root.join(match (args.agent, args.project) {
        (None | Some(Agent::Codex), _) => ".agents/skills/hapx",
        (Some(Agent::Claude), _) => ".claude/skills/hapx",
        (Some(Agent::Copilot), false) => ".copilot/skills/hapx",
        (Some(Agent::Copilot), true) => ".github/skills/hapx",
        (Some(Agent::OpenCode), false) => ".config/opencode/skills/hapx",
        (Some(Agent::OpenCode), true) => ".opencode/skills/hapx",
        (Some(Agent::AtomCode), _) => ".atomcode/skills/hapx",
        (Some(Agent::Pi), false) => ".pi/agent/skills/hapx",
        (Some(Agent::Pi), true) => ".pi/skills/hapx",
        (Some(Agent::Cursor), _) => ".cursor/skills/hapx",
    }))
}

fn destination_under(directory: &Path, cwd: &Path) -> PathBuf {
    let parent = if directory.is_absolute() {
        directory.to_path_buf()
    } else {
        cwd.join(directory)
    };
    parent.join("hapx")
}

#[derive(Args, Debug)]
pub struct AgentArgs {
    #[command(subcommand)]
    pub command: AgentCommand,
}

#[derive(Subcommand, Debug)]
pub enum AgentCommand {
    /// Manage the bundled hapx Agent Skill
    Skill(SkillArgs),
}

#[derive(Args, Debug)]
pub struct SkillArgs {
    #[command(subcommand)]
    pub command: SkillCommand,
}

#[derive(Subcommand, Debug)]
pub enum SkillCommand {
    /// Link the bundled skill into an agent's conventional directory
    Install(InstallSkillArgs),
    /// Link the bundled skill under an arbitrary directory
    Link(DirectorySkillArgs),
    /// Copy the bundled skill under an arbitrary directory
    Copy(DirectorySkillArgs),
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agent {
    Codex,
    Claude,
    Copilot,
    #[value(name = "opencode")]
    OpenCode,
    #[value(name = "atomcode")]
    AtomCode,
    Pi,
    Cursor,
}

#[derive(Args, Debug)]
pub struct InstallSkillArgs {
    /// Install for a specific AI coding agent
    #[arg(long, value_enum)]
    pub agent: Option<Agent>,
    /// Install under the effective working directory instead of the user home
    #[arg(long)]
    pub project: bool,
    /// Replace an existing link, file, or recognized hapx skill directory
    #[arg(short, long)]
    pub force: bool,
}

#[derive(Args, Debug)]
pub struct DirectorySkillArgs {
    /// Parent directory under which the hapx skill directory is created
    #[arg(value_name = "DIRECTORY", value_hint = clap::ValueHint::DirPath)]
    pub directory: PathBuf,
    /// Replace an existing link, file, or recognized hapx skill directory
    #[arg(short, long)]
    pub force: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        assets::HAPX_SKILL,
        cli::{Cli, Command},
    };
    use clap::{Parser, error::ErrorKind};

    #[test]
    fn plans_user_and_project_directories_for_every_agent() {
        let home = Path::new("/home/user");
        let project = Path::new("/workspace/project");
        for (agent, user_relative, project_relative) in [
            (Agent::Codex, ".agents/skills/hapx", ".agents/skills/hapx"),
            (Agent::Claude, ".claude/skills/hapx", ".claude/skills/hapx"),
            (
                Agent::Copilot,
                ".copilot/skills/hapx",
                ".github/skills/hapx",
            ),
            (
                Agent::OpenCode,
                ".config/opencode/skills/hapx",
                ".opencode/skills/hapx",
            ),
            (
                Agent::AtomCode,
                ".atomcode/skills/hapx",
                ".atomcode/skills/hapx",
            ),
            (Agent::Pi, ".pi/agent/skills/hapx", ".pi/skills/hapx"),
            (Agent::Cursor, ".cursor/skills/hapx", ".cursor/skills/hapx"),
        ] {
            assert_eq!(
                install_destination(
                    &InstallSkillArgs {
                        agent: Some(agent),
                        project: false,
                        force: false,
                    },
                    project,
                    Some(home),
                )
                .unwrap(),
                home.join(user_relative)
            );
            assert_eq!(
                install_destination(
                    &InstallSkillArgs {
                        agent: Some(agent),
                        project: true,
                        force: false,
                    },
                    project,
                    Some(home),
                )
                .unwrap(),
                project.join(project_relative)
            );
        }
    }

    #[test]
    fn default_install_is_user_level_and_agent_neutral() {
        assert_eq!(
            install_destination(
                &InstallSkillArgs {
                    agent: None,
                    project: false,
                    force: false,
                },
                Path::new("/workspace/project"),
                Some(Path::new("/home/user")),
            )
            .unwrap(),
            Path::new("/home/user/.agents/skills/hapx")
        );
        assert!(
            install_destination(
                &InstallSkillArgs {
                    agent: None,
                    project: false,
                    force: false,
                },
                Path::new("/workspace/project"),
                None,
            )
            .unwrap_err()
            .to_string()
            .contains("home directory")
        );
    }

    #[test]
    fn project_uses_the_effective_working_directory_without_discovery() {
        let nested = Path::new("/workspace/project/apps/demo");
        assert_eq!(
            install_destination(
                &InstallSkillArgs {
                    agent: None,
                    project: true,
                    force: false,
                },
                nested,
                None,
            )
            .unwrap(),
            nested.join(".agents/skills/hapx")
        );
    }

    #[test]
    fn arbitrary_directory_is_a_parent_and_resolves_from_context() {
        assert_eq!(
            destination_under(Path::new("skills"), Path::new("/workspace")),
            Path::new("/workspace/skills/hapx")
        );
        assert_eq!(
            destination_under(Path::new("/shared/skills"), Path::new("/workspace")),
            Path::new("/shared/skills/hapx")
        );
    }

    #[test]
    fn cli_parses_the_new_surface_and_rejects_the_removed_one() {
        for command in [
            vec!["hapx", "agent", "skill", "install"],
            vec![
                "hapx",
                "agent",
                "skill",
                "install",
                "--project",
                "--agent",
                "opencode",
            ],
            vec!["hapx", "agent", "skill", "link", "shared"],
            vec!["hapx", "agent", "skill", "copy", "shared", "--force"],
        ] {
            assert!(matches!(
                Cli::try_parse_from(command).unwrap().command,
                Command::Agent(_)
            ));
        }
        assert_eq!(
            Cli::try_parse_from(["hapx", "init", "skill"])
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidSubcommand
        );
        assert_eq!(
            Cli::try_parse_from(["hapx", "agent", "skill", "install", "--agent", "unknown",])
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidValue
        );
    }

    #[test]
    fn every_hapx_command_in_the_bundled_skill_matches_the_cli() {
        fn check_markdown(directory: &include_dir::Dir<'_>) -> usize {
            let mut checked = 0;
            for file in directory
                .files()
                .filter(|file| file.path().extension() == Some(std::ffi::OsStr::new("md")))
            {
                let contents = file.contents_utf8().unwrap();
                for command in contents
                    .split('`')
                    .enumerate()
                    .filter(|(index, _)| index % 2 == 1)
                    .map(|(_, code)| code)
                    .filter(|code| code.starts_with("hapx "))
                {
                    match Cli::try_parse_from(command.split_whitespace()) {
                        Ok(_) => {}
                        Err(error) if error.kind() == ErrorKind::DisplayHelp => {}
                        Err(error) => panic!(
                            "skill command `{command}` in {} is invalid: {error}",
                            file.path().display()
                        ),
                    }
                    checked += 1;
                }
            }
            checked + directory.dirs().map(check_markdown).sum::<usize>()
        }
        assert!(
            check_markdown(&HAPX_SKILL) > 0,
            "expected the skill to contain command examples"
        );
    }
}
