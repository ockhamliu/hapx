//! The honest opt-in contract for tests that need external state.
//!
//! A test that needs a real binary, a real installation or a real project must
//! never turn "I could not find it" into a green result. This module is the one
//! place that decides how that is reported:
//!
//! * a *permissive* suite — one that runs under the default `cargo test` and
//!   legitimately disables itself when the environment did not opt in — prints
//!   [`skip`]'s machine-greppable line and returns;
//! * an *explicitly requested* dependency — an `#[ignore]`d test the runner
//!   asked for, or a variable someone set — that cannot be located is
//!   [`fail_missing`]: a panic carrying the same marker, never an `ok`.
//!
//! Every message starts with [`SKIP_MARKER`], so a CI log can be scanned for
//! `HAPX-SKIP:`. A run that prints one for a dependency it was told to use is
//! visibly a failure (the panic), not a pass.

use std::path::{Path, PathBuf};

/// The prefix every skip and missing-dependency line carries.
pub const SKIP_MARKER: &str = "HAPX-SKIP:";

/// The greppable line for a permissive skip.
pub fn skip_message(reason: &str) -> String {
    format!("{SKIP_MARKER} {reason}")
}

/// Print a permissive skip line; the caller then returns from the test.
pub fn skip(reason: &str) {
    eprintln!("{}", skip_message(reason));
}

/// Fail loudly: the dependency was explicitly requested but is missing.
pub fn fail_missing(reason: &str) -> ! {
    panic!("{}", skip_message(reason))
}

/// A variable's value, treating unset and empty as "not requested".
pub fn requested(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Require a variable that names an existing directory.
///
/// Calls [`fail_missing`] when it is unset, empty or not a directory: an
/// `#[ignore]`d test only runs because it was explicitly requested, so a
/// missing dependency must fail rather than skip.
pub fn required_dir(var: &str) -> PathBuf {
    let Some(path) = requested(var) else {
        fail_missing(&format!(
            "{var} is not set; this ignored opt-in test requires it"
        ));
    };
    if !path.is_dir() {
        fail_missing(&format!("{var}={} is not a directory", path.display()));
    }
    path
}

/// Require a non-empty string variable.
pub fn required_value(var: &str) -> String {
    match std::env::var(var) {
        Ok(value) if !value.is_empty() => value,
        _ => fail_missing(&format!(
            "{var} is not set; this ignored opt-in test requires it"
        )),
    }
}

/// The sibling of a test executable in the workspace's build directory.
///
/// A test binary lives at `<target>/debug/deps/<name>-<hash>`, while the
/// workspace binary it drives sits at `<target>/debug/<name>`. The two
/// `parent()` hops are the fix for a helper that stopped one hop short and
/// looked under `<workspace>/crates/target/debug`, where nothing is ever built.
pub fn binary_beside_executable(executable: &Path, name: &str) -> Option<PathBuf> {
    let build_dir = executable.parent()?.parent()?;
    let candidate = build_dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    candidate.is_file().then_some(candidate)
}

/// [`binary_beside_executable`] for this test binary.
pub fn workspace_binary(name: &str) -> Option<PathBuf> {
    binary_beside_executable(&std::env::current_exe().ok()?, name)
}

/// The pure decision behind [`required_workspace_binary`], so the "explicit
/// path wins, and a missing one is an error rather than a fallback" rule is
/// testable without touching the process environment.
pub fn choose_binary(
    var: &str,
    name: &str,
    explicit: Option<PathBuf>,
    workspace: Option<PathBuf>,
) -> Result<PathBuf, String> {
    match explicit {
        Some(path) if path.is_file() => Ok(path),
        Some(path) => Err(format!(
            "{var}={} is not a file; the explicitly requested path is never \
             silently replaced by a workspace lookup",
            path.display()
        )),
        None => workspace.ok_or_else(|| {
            format!(
                "no `{name}` binary next to the test executable and {var} is not set; \
                 build the workspace or set {var}"
            )
        }),
    }
}

/// Resolve the binary an `#[ignore]`d process test drives: `var` names it
/// explicitly (and must be a file), otherwise the workspace build next to the
/// test executable is used. A missing binary is [`fail_missing`], never a
/// silent skip.
pub fn required_workspace_binary(var: &str, name: &str) -> PathBuf {
    let explicit = requested(var);
    let workspace = workspace_binary(name);
    choose_binary(var, name, explicit, workspace).unwrap_or_else(|reason| fail_missing(&reason))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_skip_line_is_machine_greppable() {
        assert_eq!(
            skip_message("HAPX_BIN is not set"),
            "HAPX-SKIP: HAPX_BIN is not set"
        );
        assert!(skip_message("anything").starts_with(SKIP_MARKER));
    }

    /// The defect this pins: the old fallback derived
    /// `<workspace>/crates/target/debug/hapx`, one level short of the real
    /// `<workspace>/target/debug/hapx`. A test executable under
    /// `<target>/debug/deps/` must find its binary two directories up.
    #[test]
    fn a_binary_is_located_next_to_the_test_executable() {
        let temp = tempfile::tempdir().expect("tempdir");
        let debug = temp.path().join("target/debug");
        let deps = debug.join("deps");
        std::fs::create_dir_all(&deps).expect("deps");
        let executable = deps.join("stdio_config_process-deadbeef");
        std::fs::write(&executable, b"test binary").expect("test binary");
        let binary = debug.join(format!("hapx{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&binary, b"hapx").expect("hapx");

        assert_eq!(
            binary_beside_executable(&executable, "hapx"),
            Some(binary),
            "the sibling of the test executable is the workspace binary"
        );
        assert_eq!(
            binary_beside_executable(&executable, "absent"),
            None,
            "a name that was not built is not invented"
        );
    }

    #[test]
    fn an_explicit_binary_that_is_missing_is_an_error_not_a_fallback() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("hapx");
        std::fs::write(&workspace, b"workspace").expect("workspace binary");

        let explicit = temp.path().join("elsewhere/hapx");
        let reason = choose_binary(
            "HAPX_BIN",
            "hapx",
            Some(explicit.clone()),
            Some(workspace.clone()),
        )
        .expect_err("an explicit missing path must not fall back");
        assert!(reason.contains("HAPX_BIN"), "{reason}");
        assert!(reason.contains(&explicit.display().to_string()), "{reason}");

        let chosen = choose_binary("HAPX_BIN", "hapx", None, Some(workspace.clone()))
            .expect("the workspace binary is used when nothing was requested");
        assert_eq!(chosen, workspace);

        let reason = choose_binary("HAPX_BIN", "hapx", None, None)
            .expect_err("no binary anywhere is a failure");
        assert!(
            reason.contains("HAPX_BIN") && reason.contains("hapx"),
            "{reason}"
        );
    }

    #[test]
    fn an_explicit_file_is_taken_verbatim() {
        let temp = tempfile::tempdir().expect("tempdir");
        let explicit = temp.path().join("custom-hapx");
        std::fs::write(&explicit, b"hapx").expect("explicit binary");
        assert_eq!(
            choose_binary("HAPX_BIN", "hapx", Some(explicit.clone()), None),
            Ok(explicit)
        );
    }
}
