use anyhow::Result;
use clap::{Args, Subcommand};

use crate::{
    context::Context,
    process::{self, CommandExecutor, CommandSpec},
};

pub fn handle(args: ExecArgs, context: &Context) -> Result<()> {
    if context.verbose {
        for line in context.proxy.describe() {
            crate::output::detail(context, line);
        }
    }
    match args.command {
        ExecCommand::Hdc(args) => {
            let plan = hdc_forward_plan(&context.toolchain()?.hdc(), args.args, &context.proxy);
            process::SystemCommandExecutor.replace(context, &plan)
        }
    }
}

fn hdc_forward_plan(
    hdc: &std::path::Path,
    args: Vec<String>,
    proxy: &crate::proxy::ProxyPlan,
) -> CommandSpec {
    let mut plan = CommandSpec::new(hdc).args(args);
    // hdc itself does not download packages, but `hapx exec` is the generic
    // toolchain pass-through: carrying the same proxy plan keeps a future
    // network-using tool from silently running without it.
    proxy.apply_to(&mut plan);
    plan
}

#[derive(Args, Debug)]
pub struct ExecArgs {
    #[command(subcommand)]
    pub command: ExecCommand,
}
#[derive(Subcommand, Debug)]
pub enum ExecCommand {
    /// Forward to the HarmonyOS device connector (hdc)
    #[command(disable_help_flag = true)]
    Hdc(ForwardArgs),
}
#[derive(Args, Debug)]
#[command(disable_help_flag = true)]
pub struct ForwardArgs {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdc_forward_plan_preserves_every_argument_verbatim() {
        let plan = hdc_forward_plan(
            std::path::Path::new("/toolchain/hdc"),
            vec![
                "-t".to_owned(),
                "device 1".to_owned(),
                "shell".to_owned(),
                "--help".to_owned(),
            ],
            &Default::default(),
        );

        assert_eq!(plan.program, std::path::PathBuf::from("/toolchain/hdc"));
        assert_eq!(plan.args, ["-t", "device 1", "shell", "--help"]);
        assert!(plan.cwd.is_none());
        assert!(plan.env.is_empty());
    }

    #[test]
    fn hdc_forward_plan_carries_the_unified_proxy_plan() {
        let proxy = crate::proxy::ProxyConfig::resolve(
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
        .unwrap();
        let plan = hdc_forward_plan(
            std::path::Path::new("/toolchain/hdc"),
            vec!["list".to_owned(), "targets".to_owned()],
            &proxy,
        );
        assert_eq!(
            plan.env
                .iter()
                .find(|(key, _)| key == "HTTPS_PROXY")
                .map(|(_, value)| value.to_str().unwrap()),
            Some("http://proxy-user:sample-secret@proxy.example:8080")
        );
        assert!(plan.env_remove.iter().any(|key| key == "no_proxy"));
    }

    #[test]
    fn hdc_forward_plan_allows_an_empty_argument_list() {
        let plan = hdc_forward_plan(std::path::Path::new("hdc"), Vec::new(), &Default::default());
        assert!(plan.args.is_empty());
    }

    #[test]
    fn hdc_forward_plan_carries_the_documented_hilog_replacement() {
        // Device logs go through the unchanged `exec hdc` passthrough, so the
        // hilog invocation it documents must survive this layer verbatim.
        let plan = hdc_forward_plan(
            std::path::Path::new("/toolchain/hdc"),
            ["-t", "serial 1", "shell", "hilog", "-L", "W", "-w"]
                .map(str::to_owned)
                .to_vec(),
            &Default::default(),
        );

        assert_eq!(
            plan.args,
            ["-t", "serial 1", "shell", "hilog", "-L", "W", "-w"]
        );
    }
}
