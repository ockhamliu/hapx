use std::{
    env,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};

use anyhow::{Result, bail};
use directories::{BaseDirs, ProjectDirs};

const DIRECTORY_OVERRIDES: [&str; 6] = [
    "HAPX_HOME",
    "HAPX_CONFIG_DIR",
    "HAPX_DATA_DIR",
    "HAPX_CACHE_DIR",
    "HAPX_STATE_DIR",
    "HAPX_RUNTIME_DIR",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppPaths {
    pub home: Option<PathBuf>,
    pub config: PathBuf,
    pub data: PathBuf,
    pub cache: PathBuf,
    pub state: PathBuf,
    pub runtime: PathBuf,
}

impl AppPaths {
    pub fn discover() -> Result<Self> {
        Self::from_environment(|name| env::var_os(name))
    }

    fn from_environment(mut get: impl FnMut(&str) -> Option<OsString>) -> Result<Self> {
        for name in DIRECTORY_OVERRIDES {
            validate_override(name, get(name).as_deref())?;
        }

        let project = ProjectDirs::from("", "", "hapx")
            .ok_or_else(|| anyhow::anyhow!("could not determine the user directories for hapx"))?;
        let home = nonempty(get("HAPX_HOME"));

        let config = resolve(
            nonempty(get("HAPX_CONFIG_DIR")),
            home.as_deref(),
            "config",
            project.config_local_dir(),
        );
        let data = resolve(
            nonempty(get("HAPX_DATA_DIR")),
            home.as_deref(),
            "data",
            project.data_local_dir(),
        );
        let cache = resolve(
            nonempty(get("HAPX_CACHE_DIR")),
            home.as_deref(),
            "cache",
            project.cache_dir(),
        );
        let state_default = project
            .state_dir()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| project.data_local_dir().join("state"));
        let state = resolve(
            nonempty(get("HAPX_STATE_DIR")),
            home.as_deref(),
            "state",
            &state_default,
        );
        let runtime_default = project
            .runtime_dir()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| project.cache_dir().join("runtime"));
        let runtime = resolve(
            nonempty(get("HAPX_RUNTIME_DIR")),
            home.as_deref(),
            "runtime",
            &runtime_default,
        );

        Ok(Self {
            home: home.map(PathBuf::from),
            config,
            data,
            cache,
            state,
            runtime,
        })
    }

    pub fn config_file(&self) -> PathBuf {
        self.config.join("config.toml")
    }

    /// The hapx log directory (`<state>/logs`): the one place operator-facing
    /// logs live, and the directory `hapx reset` removes.
    pub fn logs(&self) -> PathBuf {
        self.state.join("logs")
    }

    /// The root of the debug-build LSP protocol trace
    /// (`<state>/logs/lsp-trace`).
    ///
    /// Debug builds only, like the recorder that writes there: a release build
    /// has no trace to configure and no directory to name.
    #[cfg(debug_assertions)]
    pub fn lsp_trace(&self) -> PathBuf {
        self.logs().join("lsp-trace")
    }
}

pub fn discover() -> Result<AppPaths> {
    #[cfg(test)]
    if let Some(paths) = TEST_PATHS.with(|slot| slot.borrow().clone()) {
        return Ok(paths);
    }
    AppPaths::discover()
}

// The paths a unit test thread uses instead of the developer's real home.
//
// Process environment variables are global and the test harness runs tests in
// parallel, so switching `HAPX_*` in one test would race every other test's
// `discover`. A thread-local keeps the hermetic fixture on its own thread and
// leaves the process environment untouched. Integration tests run in another
// process and set the real variables on the child.
#[cfg(test)]
thread_local! {
    static TEST_PATHS: std::cell::RefCell<Option<AppPaths>> = const {
        std::cell::RefCell::new(None)
    };
}

/// Point this test thread's [`discover`] at an isolated directory tree.
#[cfg(test)]
pub(crate) fn set_test_paths(paths: AppPaths) {
    TEST_PATHS.with(|slot| *slot.borrow_mut() = Some(paths));
}

pub fn home_dir() -> Option<PathBuf> {
    BaseDirs::new().map(|directories| directories.home_dir().to_path_buf())
}

fn nonempty(value: Option<OsString>) -> Option<OsString> {
    value.filter(|value| !value.is_empty())
}

fn validate_override(name: &str, value: Option<&OsStr>) -> Result<()> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(());
    };
    if !Path::new(value).is_absolute() {
        bail!(
            "{name} must be an absolute path, got {}",
            Path::new(value).display()
        );
    }
    Ok(())
}

fn resolve(
    specific: Option<OsString>,
    home: Option<&OsStr>,
    home_child: &str,
    platform_default: &Path,
) -> PathBuf {
    specific.map(PathBuf::from).unwrap_or_else(|| {
        home.map(Path::new)
            .map(|path| path.join(home_child))
            .unwrap_or_else(|| platform_default.to_path_buf())
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[cfg(unix)]
    const HOME: &str = "/srv/hapx";
    #[cfg(windows)]
    const HOME: &str = r"C:\srv\hapx";
    #[cfg(unix)]
    const DATA: &str = "/mnt/toolchains";
    #[cfg(windows)]
    const DATA: &str = r"C:\mnt\toolchains";

    fn discover(values: &[(&str, &str)]) -> Result<AppPaths> {
        let values = values
            .iter()
            .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
            .collect::<HashMap<_, _>>();
        AppPaths::from_environment(|name| values.get(name).cloned())
    }

    #[test]
    fn home_relocates_every_directory() {
        let paths = discover(&[("HAPX_HOME", HOME)]).unwrap();

        assert_eq!(paths.config, Path::new(HOME).join("config"));
        assert_eq!(paths.data, Path::new(HOME).join("data"));
        assert_eq!(paths.cache, Path::new(HOME).join("cache"));
        assert_eq!(paths.state, Path::new(HOME).join("state"));
        assert_eq!(paths.runtime, Path::new(HOME).join("runtime"));
        assert_eq!(
            paths.config_file(),
            Path::new(HOME).join("config/config.toml")
        );
    }

    #[test]
    fn specific_override_takes_precedence_over_home() {
        let paths = discover(&[("HAPX_HOME", HOME), ("HAPX_DATA_DIR", DATA)]).unwrap();

        assert_eq!(paths.data, Path::new(DATA));
        assert_eq!(paths.config, Path::new(HOME).join("config"));
    }

    #[test]
    fn empty_override_is_ignored() {
        let paths = discover(&[("HAPX_HOME", "")]).unwrap();
        assert_eq!(paths.home, None);
        assert!(paths.config.is_absolute());
        assert!(paths.data.is_absolute());
    }

    #[test]
    fn the_log_directories_live_below_the_state_directory() {
        let paths = discover(&[("HAPX_HOME", HOME)]).unwrap();
        assert_eq!(paths.logs(), Path::new(HOME).join("state/logs"));
        #[cfg(debug_assertions)]
        assert_eq!(
            paths.lsp_trace(),
            Path::new(HOME).join("state/logs/lsp-trace"),
            "the protocol trace reuses the hapx log directory"
        );
    }

    #[test]
    fn relative_overrides_are_rejected() {
        let error = discover(&[("HAPX_CACHE_DIR", "relative/cache")]).unwrap_err();
        assert_eq!(
            error.to_string(),
            "HAPX_CACHE_DIR must be an absolute path, got relative/cache"
        );
    }
}
