//! The native Rust application template's CMake contract.
//!
//! This target runs from the default `cargo test` and drives
//! `tests/templates/native_rust_template.py`.
//!
//! # Host dependencies are declared, never skipped
//!
//! The contract needs `python3`, CMake and a host C compiler (CMake finds
//! `cc`/`clang` itself). This target locates `python3` and `cmake`, puts the
//! located CMake's directory first on the child's `PATH` (so the script's own
//! `cmake` lookup is the binary this test verified), and **fails with a
//! locating message** when either is missing. It deliberately has no "skip
//! when unavailable" branch: a skipped contract reads as a passed one.
//!
//! # What it covers
//!
//! The script itself covers the contract's cases — ABI/profile combinations,
//! `metadata`/build failures, paths containing spaces, incremental builds and
//! the user library surviving `clean` — against a recording Cargo and a fake
//! SDK, so the target is hermetic: no HarmonyOS SDK, no Rust target downloads.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The repository root, from this crate's manifest directory.
fn repository_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the repository root resolves")
}

/// The moved script, under this crate's test tree.
fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/templates/native_rust_template.py")
}

/// Locate `tool` on `path`, in order.
///
/// An absolute `tool` is used as-is. The error names the tool and the target
/// that needs it, because "not found" without a caller is not a diagnosis.
fn locate_on_path(tool: &str, path: &std::ffi::OsStr) -> Result<PathBuf, String> {
    for directory in std::env::split_paths(path) {
        for name in [
            tool.to_owned(),
            format!("{tool}{}", std::env::consts::EXE_SUFFIX),
        ] {
            let candidate = directory.join(name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(format!(
        "{tool} is required by crates/hapx/tests/native_template.rs (`{tool} --version` must \
         work); install it and put it on PATH. The template contract never skips: a missing \
         tool is a failed contract, not a passed one"
    ))
}

/// Locate `tool` on the process `PATH`.
fn require_tool(tool: &str) -> Result<PathBuf, String> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    locate_on_path(tool, &path)
}

fn python() -> PathBuf {
    require_tool("python3")
        .or_else(|_| require_tool("python"))
        .expect("python3 or python is a declared host dependency")
}

#[test]
fn the_python_script_lives_under_the_tests_tree() {
    let script = script();
    assert!(
        script.is_file(),
        "the template contract script lives at {}",
        script.display()
    );
    let text = std::fs::read_to_string(&script).expect("the script is readable");
    assert!(
        text.contains("parents[4]"),
        "the script must resolve the repository root from its new location \
         (`tests/templates/native_rust_template.py`), found: {}",
        script.display()
    );
    assert!(
        !repository_root()
            .join("tests/native_rust_template.py")
            .exists(),
        "the root tests/ entry point must not survive the migration"
    );
}

#[test]
fn a_missing_host_tool_is_reported_by_name() {
    let error = require_tool("hapx-definitely-not-a-host-tool")
        .expect_err("an absent tool is refused, never skipped");
    assert!(error.contains("hapx-definitely-not-a-host-tool"), "{error}");
    assert!(error.contains("native_template.rs"), "{error}");
    let python = python();
    assert!(python.is_file(), "{}", python.display());
}

#[test]
fn the_native_rust_template_contract_holds() {
    let python = python();
    let cmake = require_tool("cmake").expect("cmake is a declared host dependency");

    // The script invokes `cmake` by name; give it exactly the binary this test
    // verified by putting its directory first.
    let mut paths = vec![
        cmake
            .parent()
            .expect("the cmake binary has a directory")
            .to_path_buf(),
    ];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let path = std::env::join_paths(paths).expect("the search path joins");

    let output = Command::new(&python)
        .arg(script())
        .current_dir(repository_root())
        .env("PATH", path)
        .output()
        .unwrap_or_else(|error| panic!("running {}: {error}", python.display()));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "the native Rust template contract failed with {}\n--- stdout ---\n{stdout}\n--- \
         stderr ---\n{stderr}\n(host dependencies: python3={}, cmake={})",
        output.status,
        python.display(),
        cmake.display()
    );
    assert!(
        stdout.contains("OK") || stderr.contains("OK"),
        "the script reports its cases; stdout:\n{stdout}\nstderr:\n{stderr}"
    );
}
