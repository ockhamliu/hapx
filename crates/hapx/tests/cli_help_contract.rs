// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Process-level contract for help and dynamic completion.
//!
//! Help and completion run before any command dispatch: they must not need a
//! real project, toolchain, SDK, device or network, and must not write. The
//! fixed-width, color-disabled output is what a user and a shell adapter see,
//! so the assertions read the real binary instead of rendered clap internals.

#![cfg(unix)]

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

fn run(cwd: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hapx"))
        .args(arguments)
        .current_dir(cwd)
        .env("HAPX_HOME", cwd.join("home"))
        .env("NO_COLOR", "1")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("hapx should start")
}

fn entries(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path.clone());
            }
            found.push(path);
        }
    }
    found.sort();
    found
}

fn fixture_project(root: &Path) {
    fs::create_dir_all(root.join("entry/src/main")).unwrap();
    fs::write(
        root.join("build-profile.json5"),
        r#"{
            app: {
                products: [{ name: 'phone' }, { name: 'tablet' }],
                buildModeSet: [{ name: 'benchmark' }],
            },
            modules: [{
                name: 'entry',
                srcPath: './entry',
                targets: [{ name: 'debug' }],
            }],
        }"#,
    )
    .unwrap();
    fs::write(
        root.join("entry/src/main/module.json5"),
        r#"{ module: { type: 'entry', abilities: [
            { name: 'EntryAbility' },
            { name: 'MainAbility' },
        ] } }"#,
    )
    .unwrap();
}

/// `-h`/`--help` for the top level and the five project commands is pure: it
/// exits 0, writes nothing and does not need a project.
#[test]
fn help_is_read_only_and_needs_no_project() {
    let directory = tempfile::tempdir().unwrap();
    let empty = directory.path().join("empty");
    fs::create_dir_all(&empty).unwrap();
    let before = entries(directory.path());

    for command in [
        None,
        Some("build"),
        Some("sync"),
        Some("check"),
        Some("install"),
        Some("run"),
    ] {
        for flag in ["-h", "--help"] {
            let mut arguments = vec!["--color", "never"];
            if let Some(command) = command {
                arguments.push(command);
            }
            arguments.push(flag);
            let output = run(&empty, &arguments);
            assert_eq!(
                output.status.code(),
                Some(0),
                "{arguments:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(!stdout.is_empty(), "{arguments:?} printed no help");
            assert!(
                !stdout.contains('\u{1b}'),
                "{arguments:?} emitted ANSI under an explicit never-colour request"
            );
        }
    }

    assert_eq!(
        entries(directory.path()),
        before,
        "help created files: {:?}",
        entries(directory.path())
    );
}

/// A usage error is still a parse error: exit 2, stdout empty, no scan or write.
#[test]
fn argument_errors_are_usage_errors_without_side_effects() {
    let directory = tempfile::tempdir().unwrap();
    let empty = directory.path().join("empty");
    fs::create_dir_all(&empty).unwrap();
    let before = entries(directory.path());

    for command in ["build", "sync", "check", "install", "run"] {
        let output = run(&empty, &["--color", "never", command, "--modules"]);
        assert_eq!(output.status.code(), Some(2), "{command}: missing value");
        assert!(
            output.stdout.is_empty(),
            "{command} wrote stdout on a usage error"
        );
        assert!(
            !String::from_utf8_lossy(&output.stderr).is_empty(),
            "{command} reported no diagnostic"
        );

        let output = run(
            &empty,
            &["--color", "never", command, "--bogus-project-option"],
        );
        assert_eq!(
            output.status.code(),
            Some(2),
            "{command}: unknown option accepted"
        );
    }

    assert_eq!(
        entries(directory.path()),
        before,
        "a usage error wrote files"
    );
}

fn completion(project: &Path, command: &str, flag: &str) -> Vec<String> {
    let output = Command::new(env!("CARGO_BIN_EXE_hapx"))
        .args(["--", "hapx", command, flag, ""])
        .current_dir(project)
        .env("HAPX_HOME", project.join("home"))
        .env("COMPLETE", "bash")
        .env("_CLAP_COMPLETE_INDEX", "3")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("hapx should start");
    assert_eq!(
        output.status.code(),
        Some(0),
        "{command} {flag}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// The shared selection fields keep their completers on all five commands,
/// `run` keeps its own `--ability` completer, and a completion request does not
/// write to the project. `--device` completion is executor-backed (it lists
/// devices through the resolved toolchain), so its owner test in `device.rs`
/// covers it; this hermetic fixture has no device to enumerate.
#[test]
fn the_five_commands_complete_shared_fields_and_run_abilities_without_writing() {
    let directory = tempfile::tempdir().unwrap();
    let project = directory.path().join("project");
    fs::create_dir_all(&project).unwrap();
    fixture_project(&project);
    let before = entries(&project);

    for command in ["build", "sync", "check", "install", "run"] {
        let products = completion(&project, command, "--product");
        assert_eq!(products, ["phone", "tablet"], "{command} products");

        let modes = completion(&project, command, "--build-mode");
        assert!(
            modes.contains(&"benchmark".to_owned()),
            "{command} build modes: {modes:?}"
        );

        let modules = completion(&project, command, "--modules");
        assert!(
            modules.contains(&"entry".to_owned()) && modules.contains(&"entry@debug".to_owned()),
            "{command} modules: {modules:?}"
        );

        // `--ability` is `run`'s command-specific completer (the shared
        // selection never declares it); it must still discover the project's
        // abilities after the field migration.
        if command == "run" {
            let abilities = completion(&project, command, "--ability");
            assert!(
                abilities.contains(&"EntryAbility".to_owned())
                    && abilities.contains(&"MainAbility".to_owned()),
                "run abilities: {abilities:?}"
            );
            assert!(
                abilities.iter().all(|ability| ability != "entry"),
                "the module completer leaked into --ability: {abilities:?}"
            );
        }
    }

    assert_eq!(entries(&project), before, "completion wrote to the project");
}
