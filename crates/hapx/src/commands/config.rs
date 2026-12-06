use anyhow::Result;
use clap::{Args, Subcommand};

use crate::{
    context::Context,
    output,
    settings::{Key, Location, Scope},
};

#[derive(Args, Debug)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub command: ConfigCommand,
}

#[derive(Subcommand, Debug)]
pub enum ConfigCommand {
    /// Print the user-global configuration file path
    Path,
    /// Show the effective setting and its source, or read one scope
    Get {
        #[arg(value_enum)]
        key: Key,
        #[arg(long, value_enum)]
        scope: Option<Scope>,
    },
    /// Persist a setting (defaults to user-project, like toolchain use --save)
    Set {
        #[arg(value_enum)]
        key: Key,
        value: String,
        #[arg(long, value_enum, default_value = "user-project")]
        scope: Scope,
    },
    /// Remove a setting from one scope; missing values are left unchanged
    Unset {
        #[arg(value_enum)]
        key: Key,
        #[arg(long, value_enum, default_value = "user-project")]
        scope: Scope,
    },
}

pub fn handle(args: ConfigArgs, context: &Context) -> Result<()> {
    let user_config = crate::paths::discover()?.config_file();
    let (key, scope, value) = match args.command {
        ConfigCommand::Path => {
            output::result_line(user_config.display());
            return Ok(());
        }
        ConfigCommand::Get { key, scope } => {
            crate::settings::require_key(key);
            let project = if scope == Some(Scope::UserDefault) {
                None
            } else if scope.is_some() {
                Some(crate::project::discover_root(&context.cwd)?)
            } else {
                crate::project::find_root(&context.cwd)?
            };
            let setting = if let Some(scope) = scope {
                let location = Location::new(scope, project.as_deref(), &user_config)?;
                location
                    .registry()?
                    .map(|value| crate::settings::EffectiveRegistry { value, location })
            } else {
                crate::settings::effective_registry(project.as_deref(), &user_config)?
            };
            if let Some(setting) = setting {
                output::result_line(setting.value);
                output::result_line(format!(
                    "source: {} ({})",
                    setting.location.scope.as_str(),
                    setting.location.path.display()
                ));
            } else {
                output::result_line("not configured");
            }
            return Ok(());
        }
        ConfigCommand::Set { key, value, scope } => (key, scope, Some(value)),
        ConfigCommand::Unset { key, scope } => (key, scope, None),
    };
    let project = if scope == Scope::UserDefault {
        None
    } else {
        Some(crate::project::discover_root(&context.cwd)?)
    };
    let location = Location::new(scope, project.as_deref(), &user_config)?;
    location.update(key, value.as_deref())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        args: ConfigArgs,
    }

    #[test]
    fn path_subcommand_is_available() {
        let cli = TestCli::try_parse_from(["test", "path"]).unwrap();
        assert!(matches!(cli.args.command, ConfigCommand::Path));
    }
}
