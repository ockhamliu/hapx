// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The current workspace mock binary for process-level LSP tests.

use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
};

pub(crate) fn binary() -> PathBuf {
    static BINARY: OnceLock<PathBuf> = OnceLock::new();
    BINARY
        .get_or_init(|| {
            let profile = Path::new(env!("CARGO_BIN_EXE_hapx"))
                .parent()
                .expect("hapx has a profile directory");
            let fixture = profile.join(format!("lsp-test-server{}", std::env::consts::EXE_SUFFIX));
            // Workspace tests can build only the mock's test harness; an existing
            // profile binary can still implement an older protocol.
            build(profile, &fixture);
            fixture
        })
        .clone()
}

fn build(profile: &Path, fixture: &Path) {
    let cargo = std::env::var_os("CARGO")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("cargo"));
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("hapx lives in the workspace");
    let target = profile.parent().expect("profile has a target parent");
    let mut command = Command::new(cargo);
    command
        .args(["build", "-p", "lsp-test-server"])
        .current_dir(workspace)
        .env("CARGO_TARGET_DIR", target);
    match profile
        .file_name()
        .and_then(|name| name.to_str())
        .expect("profile has a name")
    {
        "debug" => {}
        "release" => {
            command.arg("--release");
        }
        other => {
            command.args(["--profile", other]);
        }
    }
    println!(
        "[lsp_fixture] ensuring current {}: {command:?}",
        fixture.display()
    );
    let output = command
        .output()
        .expect("spawn cargo build for lsp-test-server");
    assert!(
        output.status.success(),
        "cargo build -p lsp-test-server failed with {:?}:\n{}\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        fixture.is_file(),
        "cargo succeeded but the fixture is missing at {}",
        fixture.display()
    );
}
