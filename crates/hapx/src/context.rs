use std::{env, path::PathBuf};

use anyhow::{Context as _, Result};
use clap::ColorChoice;

use crate::{
    cli::GlobalArgs,
    http::HttpClient,
    output::UsageError,
    proxy::{ProxyConfig, ProxyPlan},
    toolchain::{Toolchain, ToolchainStore},
};

#[derive(Debug)]
pub struct Context {
    pub verbose: bool,
    pub quiet: bool,
    pub requested_toolchain: Option<String>,
    /// The explicit `.ets` grammar from `hapx --lang`, when the operator named
    /// one. It overrides project `arkTSVersion` inference for this invocation.
    pub language_mode: Option<arkts_lsp::syntax::LanguageMode>,
    pub cwd: PathBuf,
    /// The one activated proxy plan every external tool plan consumes.
    ///
    /// Resolved and activated exactly once, from the command line and the
    /// process environment, before any command runs. Activation starts the
    /// loopback NTLM forwarder when needed; `Debug` is redacted.
    pub proxy: ProxyPlan,
    /// hapx's own HTTP requests on the same activated plan.
    ///
    /// Built once so document downloads cannot silently re-read the
    /// environment or bypass an NTLM loopback route.
    pub http: HttpClient,
}

impl Context {
    pub fn new(global: GlobalArgs) -> Result<Self> {
        configure_colors(global.color);
        let current_dir = env::current_dir()?;
        let cwd = resolve_directory(&current_dir, global.change_directory)?;
        env::set_current_dir(&cwd)
            .with_context(|| format!("failed to change directory to {}", cwd.display()))?;
        let cwd = env::current_dir()?;
        let proxy = ProxyConfig::resolve(&global.proxy, &|name| env::var(name).ok())
            .map_err(|error| UsageError(format!("{error:#}")))?
            .activate()?;
        let http = HttpClient::new(proxy.clone());
        Ok(Self {
            verbose: global.verbose,
            quiet: global.quiet,
            requested_toolchain: global.toolchain,
            language_mode: global
                .language_mode
                .map(crate::cli::LanguageModeChoice::language_mode),
            cwd,
            proxy,
            http,
        })
    }

    /// Fetch one URL through the activated proxy plan.
    ///
    /// Command modules use this instead of a bare HTTP call so the plan stays
    /// the only place that decides direct versus proxied.
    pub(crate) fn fetch_text(&self, url: &str, verbose: bool) -> Result<String> {
        self.http.fetch_text(url, verbose)
    }

    pub fn toolchain(&self) -> Result<Toolchain> {
        ToolchainStore::open()?.resolve(self.requested_toolchain.as_deref(), &self.cwd)
    }
}

fn resolve_directory(current_dir: &std::path::Path, directory: Option<PathBuf>) -> Result<PathBuf> {
    let Some(path) = directory else {
        return Ok(current_dir.to_path_buf());
    };
    let path = if path.is_relative() {
        current_dir.join(path)
    } else {
        path
    };
    if !path.is_dir() {
        return Err(UsageError(format!(
            "--directory must point to an existing directory: {}",
            path.display()
        ))
        .into());
    }
    Ok(path)
}

fn configure_colors(choice: ColorChoice) {
    let choice = match choice {
        ColorChoice::Always => anstream::ColorChoice::Always,
        ColorChoice::Never => anstream::ColorChoice::Never,
        ColorChoice::Auto => anstream::ColorChoice::Auto,
    };
    choice.write_global();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path};

    #[test]
    fn directory_can_be_a_project_root_or_subdirectory() {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("apps/demo");
        fs::create_dir_all(project.join("entry/src/main")).unwrap();

        assert_eq!(
            resolve_directory(directory.path(), Some(PathBuf::from("apps/demo"))).unwrap(),
            project
        );
        assert_eq!(
            resolve_directory(
                directory.path(),
                Some(PathBuf::from("apps/demo/entry/src/main"))
            )
            .unwrap(),
            project.join("entry/src/main")
        );
        let error = resolve_directory(directory.path(), Some(PathBuf::from("missing")));
        assert!(
            error
                .unwrap_err()
                .to_string()
                .contains("existing directory")
        );
    }

    #[test]
    fn current_directory_can_still_be_inside_a_project() {
        assert_eq!(
            resolve_directory(Path::new("/workspace/demo/entry"), None).unwrap(),
            PathBuf::from("/workspace/demo/entry")
        );
    }
}
