use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_PROFILE: AtomicU64 = AtomicU64::new(0);

/// Start the `hapx` binary with an isolated coverage profile when the test
/// suite itself is running under `cargo llvm-cov`.
///
/// Child processes inherit `LLVM_PROFILE_FILE`. Without an isolated pattern,
/// concurrently spawned CLI processes can merge the same profile and print
/// LLVM diagnostics to the child's stderr, which pollutes output-contract
/// assertions. The timestamp keeps profiles distinct even if the operating
/// system reuses a process id during a long test run.
pub fn hapx() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hapx"));
    if let Some(profile) = env::var_os("LLVM_PROFILE_FILE")
        .map(PathBuf::from)
        .and_then(|path| path.parent().map(Path::to_path_buf))
    {
        let sequence = NEXT_PROFILE.fetch_add(1, Ordering::Relaxed);
        command.env(
            "LLVM_PROFILE_FILE",
            profile.join(format!(
                "hapx-child-{}-{sequence}.profraw",
                std::process::id()
            )),
        );
    }
    command
}
