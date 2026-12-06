use std::{
    env,
    ffi::OsStr,
    io::{self, Write},
};

use anyhow::{Result, bail};
use clap::{Args, Subcommand};

use crate::context::Context;

pub fn handle(args: CompletionArgs, _context: &Context) -> Result<()> {
    let shell = args
        .command
        .map(Into::into)
        .map(Ok)
        .unwrap_or_else(detect_shell)?;
    let completer = env::current_exe()
        .map(Into::into)
        .unwrap_or_else(|_| env::args_os().next().unwrap_or_else(|| "hapx".into()))
        .to_string_lossy()
        .into_owned();
    io::stdout().write_all(&completion_registration(shell, &completer)?)?;
    Ok(())
}

fn shell_name(shell: Shell) -> &'static str {
    match shell {
        Shell::Bash => "bash",
        Shell::Zsh => "zsh",
        Shell::Fish => "fish",
        Shell::Powershell => "powershell",
        Shell::Elvish => "elvish",
    }
}

fn completion_registration(shell: Shell, completer: &str) -> Result<Vec<u8>> {
    let shells = clap_complete::env::Shells::builtins();
    let adapter = shells
        .completer(shell_name(shell))
        .expect("built-in shell adapter");
    let mut output = Vec::new();
    adapter.write_registration("COMPLETE", "hapx", "hapx", completer, &mut output)?;
    Ok(output)
}

fn detect_shell() -> Result<Shell> {
    detect_shell_from(
        env::var_os("SHELL").as_deref(),
        env::var_os("ComSpec").as_deref(),
    )
}

fn detect_shell_from(shell: Option<&OsStr>, comspec: Option<&OsStr>) -> Result<Shell> {
    let value = shell.or(comspec).and_then(shell_executable_name);
    value.as_deref().map_or_else(
        || bail!("unable to detect the current shell; specify one explicitly"),
        shell_from_name,
    )
}

fn shell_executable_name(value: &OsStr) -> Option<String> {
    let value = value.to_str()?;
    let file_name = value.rsplit(['/', '\\']).next()?;
    let stem = file_name
        .rsplit_once('.')
        .map_or(file_name, |(stem, _extension)| stem);
    Some(stem.to_ascii_lowercase())
}

fn shell_from_name(shell: &str) -> Result<Shell> {
    match shell {
        "bash" => Ok(Shell::Bash),
        "zsh" => Ok(Shell::Zsh),
        "fish" => Ok(Shell::Fish),
        "pwsh" | "powershell" => Ok(Shell::Powershell),
        "elvish" => Ok(Shell::Elvish),
        shell => {
            bail!("unsupported shell '{shell}'; choose bash, zsh, fish, powershell, or elvish")
        }
    }
}

#[derive(Args, Debug)]
pub struct CompletionArgs {
    #[command(subcommand)]
    pub command: Option<DescribedShell>,
}
#[derive(Subcommand, Debug, Clone, Copy)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
    Powershell,
    Elvish,
}
#[derive(Subcommand, Debug, Clone, Copy)]
pub enum DescribedShell {
    /// Emit Bash completion registration
    Bash,
    /// Emit Zsh completion registration
    Zsh,
    /// Emit Fish completion registration
    Fish,
    /// Emit PowerShell completion registration
    Powershell,
    /// Emit Elvish completion registration
    Elvish,
}

impl From<DescribedShell> for Shell {
    fn from(value: DescribedShell) -> Self {
        match value {
            DescribedShell::Bash => Self::Bash,
            DescribedShell::Zsh => Self::Zsh,
            DescribedShell::Fish => Self::Fish,
            DescribedShell::Powershell => Self::Powershell,
            DescribedShell::Elvish => Self::Elvish,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_names_map_to_completion_shells() {
        assert!(matches!(shell_from_name("bash"), Ok(Shell::Bash)));
        assert!(matches!(shell_from_name("pwsh"), Ok(Shell::Powershell)));
        assert!(shell_from_name("nushell").is_err());
    }

    #[test]
    fn every_supported_shell_has_the_expected_adapter_name() {
        assert_eq!(shell_name(Shell::Bash), "bash");
        assert_eq!(shell_name(Shell::Zsh), "zsh");
        assert_eq!(shell_name(Shell::Fish), "fish");
        assert_eq!(shell_name(Shell::Powershell), "powershell");
        assert_eq!(shell_name(Shell::Elvish), "elvish");
        assert!(matches!(shell_from_name("zsh"), Ok(Shell::Zsh)));
        assert!(matches!(shell_from_name("fish"), Ok(Shell::Fish)));
        assert!(matches!(
            shell_from_name("powershell"),
            Ok(Shell::Powershell)
        ));
        assert!(matches!(shell_from_name("elvish"), Ok(Shell::Elvish)));
    }

    #[test]
    fn shell_detection_uses_shell_then_windows_comspec() {
        assert!(matches!(
            detect_shell_from(Some(OsStr::new("/bin/ZSH")), Some(OsStr::new("pwsh.exe"))),
            Ok(Shell::Zsh)
        ));
        assert!(matches!(
            detect_shell_from(
                None,
                Some(OsStr::new("C:\\Windows\\System32\\PowerShell.exe"))
            ),
            Ok(Shell::Powershell)
        ));
        assert!(detect_shell_from(None, None).is_err());
        assert!(detect_shell_from(Some(OsStr::new("/bin/nu")), None).is_err());
    }

    #[test]
    fn completion_registration_targets_hapx_and_requested_executable() {
        for shell in [
            Shell::Bash,
            Shell::Zsh,
            Shell::Fish,
            Shell::Powershell,
            Shell::Elvish,
        ] {
            let registration = completion_registration(shell, "/opt/hapx/bin/hapx").unwrap();
            let registration = String::from_utf8(registration).unwrap();
            assert!(registration.contains("hapx"));
            assert!(registration.contains("COMPLETE"));
        }
    }

    #[test]
    fn described_shells_convert_without_losing_variants() {
        assert!(matches!(DescribedShell::Bash.into(), Shell::Bash));
        assert!(matches!(DescribedShell::Zsh.into(), Shell::Zsh));
        assert!(matches!(DescribedShell::Fish.into(), Shell::Fish));
        assert!(matches!(
            DescribedShell::Powershell.into(),
            Shell::Powershell
        ));
        assert!(matches!(DescribedShell::Elvish.into(), Shell::Elvish));
    }
}
