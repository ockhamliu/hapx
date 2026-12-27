//! A hermetic `hapx serve lsp --experimental` **session**: the one declaration
//! of what a process test's environment looks like now that hapx is the only
//! product entry.
//!
//! # Why the environment is built, not passed as roots
//!
//! `hapx serve lsp --experimental` discovers the project from `--project-path`,
//! resolves the SDK from a **registered toolchain** below `HAPX_DATA_DIR`, and
//! computes one per-project cache below `HAPX_CACHE_DIR`. A test therefore
//! builds the environment hapx discovers rather than naming three roots, and
//! every process test must build it the *same* way or the levels drift apart.
//!
//! # The layout this writes
//!
//! ```text
//! <temp>/project/                                  --project-path
//! <temp>/data/toolchains/api-6.0-ide-1.0/ide/sdk/default/sdk-pkg.json
//! <temp>/cache/                                    HAPX_CACHE_DIR
//! <temp>/state/                                    HAPX_STATE_DIR (debug trace)
//! ```
//!
//! The toolchain name carries the versions hapx reads from a real installation
//! (`api-<sdk>-ide-<main>`), so no `Resources/product-info.json` is needed; and
//! the SDK below `sdk/default` carries only the identity file, so a session that
//! starts at all is itself proof hapx did not fall back to the DevEco broker
//! (which needs Node and an `index.js` entry).
//!
//! # Using it
//!
//! * [`HapxSession::new`] gives the empty environment; a test writes its own
//!   project below [`project_root`](HapxSession::project_root).
//! * [`HapxSession::materialize`] writes an [`SdkFixture`] table — the same
//!   project + SDK declaration tree the in-memory protocol tests use — into the
//!   session, so the process level and the in-memory level ask about one tree.
//! * [`HapxSession::command`] is the `hapx` command line, with the environment
//!   every process test must set (`HAPX_DATA_DIR`, `HAPX_CACHE_DIR`,
//!   `HAPX_STATE_DIR`, `HAPX_TOOLCHAIN`) and the developer's own hapx overrides
//!   removed.
//!
//! The binary is passed in rather than resolved here: only the *test crate*
//! knows `CARGO_BIN_EXE_hapx`, and a helper that guessed at it would be able to
//! skip silently.

use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

use arkts_lsp::base_db::MemLoaderIo;

use crate::sdk_fixture::SdkFixture;

/// The registered toolchain every hermetic session serves.
///
/// hapx derives the SDK and IDE versions from this name
/// (`api-<sdk>-ide-<main>`), which is what lets the fixture ship no
/// `Resources/product-info.json`.
pub const TOOLCHAIN_NAME: &str = "api-6.0-ide-1.0";

/// The SDK identity file a toolchain's `sdk/default` must declare.
pub const SDK_IDENTITY_FILE: &str = "sdk-pkg.json";

/// The identity a hermetic toolchain declares: the fields a real installed SDK
/// declares, so the startup summary and the plan's metadata are exercised with
/// a faithful shape.
pub const SDK_IDENTITY: &str = r#"{ "data": { "version": "6.0.0.1", "apiVersion": "6.0", "displayName": "Hermetic 6.0.0", "platformVersion": "6.0.0" } }"#;

/// One hermetic hapx session environment.
pub struct HapxSession {
    /// Owns every directory below.
    _temp: tempfile::TempDir,
    /// The project `--project-path` names.
    pub project_root: PathBuf,
    /// `HAPX_DATA_DIR`: the toolchain store.
    pub data_dir: PathBuf,
    /// `HAPX_CACHE_DIR`: the cache base the server namespaces per project.
    pub cache_root: PathBuf,
    /// `HAPX_STATE_DIR`: where a debug build records its protocol trace, kept
    /// out of the developer's real hapx state directory.
    pub state_dir: PathBuf,
    /// The toolchain's `sdk/default`, the platform directory the server reads.
    pub sdk_root: PathBuf,
    /// The table [`materialize`](Self::materialize) wrote, with its roots
    /// rewritten to this session, or `None` before that call.
    fixture: Option<SdkFixture>,
}

impl Default for HapxSession {
    fn default() -> Self {
        HapxSession::new()
    }
}

impl HapxSession {
    /// An empty hermetic environment: an empty project directory, a toolchain
    /// whose SDK holds only its identity file, and empty cache/state
    /// directories.
    pub fn new() -> HapxSession {
        let temp = tempfile::tempdir().expect("a session tempdir");
        // Canonical, because both `hapx` and the server resolve the project
        // root, and a URI or an answer built from the raw tempdir path would
        // not compare equal to one built from the canonical path.
        let root = temp.path().canonicalize().unwrap_or_else(|_| {
            panic!(
                "the session tempdir {} is resolvable",
                temp.path().display()
            )
        });
        let project_root = root.join("project");
        let data_dir = root.join("data");
        let cache_root = root.join("cache");
        let state_dir = root.join("state");
        let sdk_root = data_dir
            .join("toolchains")
            .join(TOOLCHAIN_NAME)
            .join("ide/sdk/default");
        for directory in [&project_root, &sdk_root, &cache_root, &state_dir] {
            std::fs::create_dir_all(directory).expect("a session directory");
        }
        std::fs::write(sdk_root.join(SDK_IDENTITY_FILE), SDK_IDENTITY).expect("the SDK identity");
        HapxSession {
            _temp: temp,
            project_root,
            data_dir,
            cache_root,
            state_dir,
            sdk_root,
            fixture: None,
        }
    }

    /// Write an [`SdkFixture`] table into this session and remember it.
    ///
    /// The fixture's project files land below [`project_root`](Self::project_root)
    /// and its SDK files below [`sdk_root`](Self::sdk_root) — the registered
    /// toolchain's platform directory — so the session serves the same tree the
    /// in-memory protocol tests publish through [`mem_io`](Self::mem_io). The
    /// session's `sdk-pkg.json` is written first and is never part of the table,
    /// so it survives.
    pub fn materialize(&mut self, fixture: SdkFixture) -> std::io::Result<()> {
        let fixture = fixture.with_roots(self.project_root.clone(), self.sdk_root.clone());
        fixture.materialize_at(&self.project_root, &self.sdk_root)?;
        self.fixture = Some(fixture);
        Ok(())
    }

    /// A session whose registered toolchain serves **an existing installed
    /// platform directory** instead of a hermetic SDK written below the data
    /// directory.
    ///
    /// This is the opt-in shape: `platform_dir` is a user's installation
    /// (`<HAPX_DEVECO_ROOT>/sdk/default`), read-only, and the registration is a
    /// symlink to it, so nothing below the installation is created, written or
    /// removed. The caller owns the environment that names it — an `#[ignore]`d
    /// test's own opt-in variable — because nothing here guesses an install.
    ///
    /// Unix only, like the toolchain layout it links to.
    #[cfg(unix)]
    pub fn linking_sdk(platform_dir: &Path) -> HapxSession {
        let session = HapxSession::new();
        // The hermetic platform directory is replaced by the link: the session
        // must serve the installed SDK, and the identity file that made the
        // hermetic directory legal belongs to the installation here.
        std::fs::remove_dir_all(&session.sdk_root).expect("the hermetic SDK directory");
        std::os::unix::fs::symlink(platform_dir, &session.sdk_root).unwrap_or_else(|error| {
            panic!(
                "failed to link the installed SDK {} at {}: {error}",
                platform_dir.display(),
                session.sdk_root.display()
            )
        });
        session
    }

    /// The fixture table [`materialize`](Self::materialize) wrote, published
    /// into a recording provider at this session's roots.
    ///
    /// Exactly [`crate::sdk_fixture::Materialized::mem_io`]'s contract: an
    /// in-process comparison session reads every source and SDK file from the
    /// same table the child process reads from disk.
    pub fn mem_io(&self) -> Arc<MemLoaderIo> {
        self.fixture
            .as_ref()
            .expect("materialize() ran before mem_io()")
            .mem_io()
    }

    /// The absolute path of a project-relative file.
    pub fn path(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.project_root.join(rel)
    }

    /// The absolute path of an SDK-relative file.
    pub fn sdk_path(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.sdk_root.join(rel)
    }

    /// The canonical fixture page's path.
    pub fn page_path(&self) -> PathBuf {
        self.path(crate::sdk_fixture::PAGE_REL)
    }

    /// The `hapx serve lsp --experimental` command that serves this session.
    ///
    /// `extra_args` are the native backend's own options (`--max-files`,
    /// `--batch-files`, …), appended after the fixed ones. The working
    /// directory is the project root, so a test can drop `--project-path` on
    /// purpose to exercise discovery from the process's directory.
    pub fn command(&self, binary: &Path, extra_args: &[&str]) -> Command {
        self.command_for_project(binary, &self.project_root, extra_args)
    }

    /// [`command`](Self::command) for a project that is **not** this session's
    /// own directory.
    ///
    /// What makes a session hermetic is the toolchain/cache/state environment,
    /// not the project: a test that drives a project committed in a crate
    /// (`crates/arkts/lsp/tests/fixtures/…`) names it directly instead of
    /// copying it into the session.
    pub fn command_for_project(
        &self,
        binary: &Path,
        project_root: &Path,
        extra_args: &[&str],
    ) -> Command {
        let mut command = self.environment_command(binary);
        command
            .arg("serve")
            .arg("lsp")
            .arg("--experimental")
            .arg("--project-path")
            .arg(project_root);
        for argument in extra_args {
            command.arg(argument);
        }
        command.current_dir(project_root);
        command
    }

    /// This session's environment with **no arguments**: the caller owns the
    /// subcommand and every flag.
    ///
    /// [`command`](Self::command) and [`command_for_project`](Self::command_for_project)
    /// are the two shapes the native server's own tests use. The shared host is
    /// a different subcommand (`serve lsp-host`), and the bridge deliberately
    /// names no `--project-path`, so this is the one place their environment —
    /// toolchain store, cache, state, and the removal of the developer's own
    /// overrides — is spelled.
    pub fn environment_command(&self, binary: &Path) -> Command {
        let mut command = Command::new(binary);
        command
            .current_dir(&self.project_root)
            .env("HAPX_DATA_DIR", &self.data_dir)
            .env("HAPX_CACHE_DIR", &self.cache_root)
            .env("HAPX_STATE_DIR", &self.state_dir)
            .env("HAPX_TOOLCHAIN", TOOLCHAIN_NAME)
            // The developer's own overrides must never reach a test session:
            // the data directory is what decides which SDK is served.
            .env_remove("HAPX_HOME")
            .env_remove("HAPX_CONFIG_DIR")
            .env_remove("HAPX_RUNTIME_DIR");
        command
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdk_fixture::{ABILITY_DECLARATION_REL, KIT_PAGE};

    #[test]
    fn the_layout_is_the_one_hapx_discovers() {
        let session = HapxSession::new();
        assert_eq!(
            session.sdk_root,
            session
                .data_dir
                .join("toolchains")
                .join(TOOLCHAIN_NAME)
                .join("ide/sdk/default"),
            "the platform directory is what Toolchain::sdk_root reads"
        );
        assert!(
            session.sdk_root.join(SDK_IDENTITY_FILE).is_file(),
            "a registered toolchain needs its identity file"
        );
        assert!(session.cache_root.is_dir() && session.state_dir.is_dir());
    }

    #[test]
    fn a_materialized_fixture_lands_below_the_toolchain_sdk() {
        let mut session = HapxSession::new();
        session
            .materialize(SdkFixture::kit_import())
            .expect("the fixture materializes");

        assert!(session.page_path().is_file(), "the project page is written");
        assert_eq!(
            std::fs::read_to_string(session.sdk_path(ABILITY_DECLARATION_REL)).unwrap(),
            crate::sdk_fixture::ABILITY_DECLARATION
        );
        assert_eq!(
            std::fs::read_to_string(session.page_path()).unwrap(),
            KIT_PAGE
        );
        assert!(
            session.sdk_root.join(SDK_IDENTITY_FILE).is_file(),
            "the session's own identity file survives the table"
        );
    }

    #[test]
    fn the_command_is_hapx_serving_this_session() {
        let session = HapxSession::new();
        let command = session.command(Path::new("/bin/hapx"), &["--max-files", "0"]);
        let arguments: Vec<_> = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            arguments,
            vec![
                "serve",
                "lsp",
                "--experimental",
                "--project-path",
                session.project_root.to_str().unwrap(),
                "--max-files",
                "0",
            ]
        );
        let environment: Vec<(String, Option<String>)> = command
            .get_envs()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.map(|value| value.to_string_lossy().into_owned()),
                )
            })
            .collect();
        let value_of = |name: &str| {
            environment
                .iter()
                .find(|(key, _)| key == name)
                .unwrap_or_else(|| panic!("{name} is set on the command"))
                .1
                .clone()
        };
        for variable in [
            "HAPX_DATA_DIR",
            "HAPX_CACHE_DIR",
            "HAPX_STATE_DIR",
            "HAPX_TOOLCHAIN",
        ] {
            assert!(value_of(variable).is_some(), "{variable} carries a value");
        }
        assert_eq!(
            value_of("HAPX_HOME"),
            None,
            "the developer's home override is always removed"
        );
    }
}
