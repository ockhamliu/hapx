// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Global toolchain selection is exact-name matching.
//!
//! The global `--toolchain`, `HAPX_TOOLCHAIN`, and the project/user configuration
//! selections all share one resolver, and that resolver now compares against the
//! registered names byte-for-byte instead of accepting a prefix. These tests run the
//! real binary against a hermetic toolchain registry so the contract is measured at
//! the process boundary: which external tool actually ran, which failure ran nothing,
//! what the shell is offered, and what the management subcommands still accept.
//!
//! Nothing here reads or modifies the developer's real DevEco installation: every
//! registration is a directory under a temporary `HAPX_HOME`, and the temporary
//! directories clean themselves up.

#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use tempfile::TempDir;

/// One registration, as laid out under `HAPX_HOME`.
struct Registration {
    name: &'static str,
    kind: &'static str,
    /// A name no `api-<sdk>-<kind>-<main>` pattern matches, so `list()` has to read
    /// the registration's own metadata; it stays just as selectable.
    needs_metadata: bool,
}

const IDE: &str = "ide";
const CLT: &str = "clt";

struct Harness {
    home: TempDir,
    cwd: TempDir,
}

impl Harness {
    fn new() -> Self {
        let home = tempfile::tempdir().expect("temporary hapx home");
        let cwd = tempfile::tempdir().expect("temporary working directory");
        fs::create_dir_all(home.path().join("data/toolchains")).expect("toolchain registry");
        Self { home, cwd }
    }

    fn registry(&self) -> PathBuf {
        self.home.path().join("data/toolchains")
    }

    /// The hapx-managed component directory a registration resolves to.
    fn component(&self, name: &str, kind: &str) -> PathBuf {
        self.registry().join(name).join(kind)
    }

    /// Register a toolchain and lay down an `Emulator` executable that records the
    /// path it was run from, which is how a test proves *which* installation a
    /// selection actually chose.
    fn register(&self, registration: &Registration) -> PathBuf {
        let component = self.component(registration.name, registration.kind);
        fs::create_dir_all(&component).expect("registration directory");
        if registration.needs_metadata {
            write(
                &component.join("sdk/default/sdk-pkg.json"),
                r#"{"data":{"platformVersion":"5.0.0.12"}}"#,
            );
            write(
                &component.join("version.txt"),
                "# Command Line Tools\n# Version: 5.0.1.20\n",
            );
        }
        let emulator = component.join("tools/emulator/Emulator");
        fs::create_dir_all(emulator.parent().expect("emulator parent")).unwrap();
        write(
            &emulator,
            &format!("#!/bin/sh\necho \"$0\" >> '{}'\n", self.calls().display()),
        );
        fs::set_permissions(&emulator, fs::Permissions::from_mode(0o755))
            .expect("executable fake emulator");
        component
    }

    fn register_all(&self) -> Vec<PathBuf> {
        REGISTRATIONS
            .iter()
            .map(|registration| self.register(registration))
            .collect()
    }

    /// Where every fake external tool appends the path it was invoked as.
    fn calls(&self) -> PathBuf {
        self.home.path().join("external-calls.log")
    }

    fn executed(&self) -> Vec<String> {
        match fs::read_to_string(self.calls()) {
            Ok(text) => text.lines().map(str::to_owned).collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Forget the external runs recorded so far, so an assertion after several
    /// runs covers only the run it follows.
    fn reset_calls(&self) {
        match fs::remove_file(self.calls()) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("failed to reset the external calls log: {error}"),
        }
    }

    fn set_default_link(&self, target: &str) {
        std::os::unix::fs::symlink(Path::new(target), self.registry().join("default"))
            .expect("default link");
    }

    /// Register a toolchain whose external installation is already gone: the hapx
    /// registration directory holds a dangling component link, exactly the state a
    /// real store reaches when DevEco is uninstalled. Nothing can run from it, and
    /// no real installation is touched.
    fn register_with_missing_installation(&self, registration: &Registration) {
        let name_dir = self.registry().join(registration.name);
        fs::create_dir_all(&name_dir).expect("registration directory");
        std::os::unix::fs::symlink("missing-external", name_dir.join(registration.kind))
            .expect("dangling component link");
    }

    /// Write the selection into the project configuration layer.
    fn project_config(&self, file: &str, selection: &str) {
        let hapx = self.cwd.path().join(".hapx");
        fs::create_dir_all(&hapx).expect("project configuration directory");
        fs::write(hapx.join(file), format!("toolchain = '{selection}'\n")).expect("project config");
    }

    /// Make the working directory look like a HarmonyOS project root.
    fn as_project(&self) -> PathBuf {
        let project = self.cwd.path();
        write(&project.join("hvigor/hvigor-config.json5"), "{}");
        write(
            &project.join("build-profile.json5"),
            "{ app: { products: [{ name: 'default' }] }, modules: [{ name: 'entry', srcPath: './entry' }] }",
        );
        write(
            &project.join("AppScope/app.json5"),
            "{ app: { bundleName: 'com.example.selection' } }",
        );
        project.to_path_buf()
    }

    /// Write the `--save home` record for the current working directory. The
    /// user-global configuration lives at `<HAPX_HOME>/config/config.toml`.
    fn home_override(&self, project: &Path, selection: &str) {
        let key = project.canonicalize().expect("canonical project");
        let body = format!(
            "schema_version = 1\n\n[overrides.{key:?}]\ntoolchain = '{selection}'\n",
            key = key.display()
        );
        write(&self.config_file(), &body);
    }

    /// The user-global configuration file the binary reads under this home.
    fn config_file(&self) -> PathBuf {
        self.home.path().join("config/config.toml")
    }

    /// Run `hapx` with an isolated home, no inherited toolchain selection, and an
    /// optional extra environment.
    fn run(&self, arguments: &[&str], environment: &[(&str, &str)]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hapx"));
        command
            .args(["--color", "never"])
            .args(arguments)
            .current_dir(self.cwd.path())
            .env("HAPX_HOME", self.home.path())
            .env_remove("HAPX_CONFIG_DIR")
            .env_remove("HAPX_DATA_DIR")
            .env_remove("HAPX_CACHE_DIR")
            .env_remove("HAPX_STATE_DIR")
            .env_remove("HAPX_RUNTIME_DIR")
            .env_remove("HAPX_TOOLCHAIN");
        for (key, value) in environment {
            command.env(key, value);
        }
        command.output().expect("hapx should start")
    }

    /// Ask a command with the global selection, which is the path under test.
    fn select(&self, selection: &str) -> Output {
        self.run(
            &[
                "--toolchain",
                selection,
                "emulator",
                "image",
                "list",
                "--all",
                "--device-type",
                "phone",
            ],
            &[],
        )
    }
}

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().expect("parent directory")).unwrap();
    fs::write(path, contents).unwrap();
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// An IDE registration, a CLT registration, and a registration whose name matches
/// no version pattern: together these are the shapes `hapx toolchain list` can hold.
const REGISTRATIONS: &[Registration] = &[
    Registration {
        name: "api-9.9-ide-1.0",
        kind: IDE,
        needs_metadata: false,
    },
    Registration {
        name: "api-9.9.1-clt-2.0",
        kind: CLT,
        needs_metadata: false,
    },
    Registration {
        name: "studio-canary",
        kind: CLT,
        needs_metadata: true,
    },
];

// -- success paths -----------------------------------------------------------

/// Every legal registered full name selects exactly its own installation, whatever
/// shape the name has, and the recording external tool proves which one ran.
#[test]
fn every_registered_full_name_selects_its_own_installation() {
    for registration in REGISTRATIONS {
        let harness = Harness::new();
        let component = harness.register(registration);
        let output = harness.select(registration.name);
        assert!(
            output.status.success(),
            "{} should select: {}",
            registration.name,
            stderr(&output)
        );
        assert_eq!(
            harness.executed(),
            vec![
                component
                    .join("tools/emulator/Emulator")
                    .display()
                    .to_string()
            ],
            "the selected toolchain's own tool must be the one that ran"
        );
    }
}

/// Zero, one and many registrations all keep their documented behavior: one
/// registration still needs no selection at all, and selecting by name works.
#[test]
fn registration_count_boundaries_keep_their_rules() {
    let harness = Harness::new();
    let output = harness.run(&["toolchain", "list"], &[]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        harness.executed().is_empty(),
        "an empty registry runs nothing"
    );

    let component = harness.register(&REGISTRATIONS[0]);
    let output = harness.run(
        &[
            "emulator",
            "image",
            "list",
            "--all",
            "--device-type",
            "phone",
        ],
        &[],
    );
    assert!(
        output.status.success(),
        "the only registration is selected without a selection: {}",
        stderr(&output)
    );
    assert_eq!(
        harness.executed(),
        vec![
            component
                .join("tools/emulator/Emulator")
                .display()
                .to_string()
        ]
    );
}

/// A registered name that is also a prefix of another registration selects itself.
/// Under the old resolution this was reported as a prefix ambiguity.
#[test]
fn a_full_name_that_is_a_prefix_of_another_selects_itself() {
    let harness = Harness::new();
    let short = harness.register(&Registration {
        name: "api-9.9",
        kind: CLT,
        needs_metadata: true,
    });
    harness.register(&Registration {
        name: "api-9.9.1-ide-1.0",
        kind: IDE,
        needs_metadata: false,
    });

    let output = harness.select("api-9.9");

    assert!(
        output.status.success(),
        "an exact name must not be reported as ambiguous: {}",
        stderr(&output)
    );
    assert_eq!(
        harness.executed(),
        vec![short.join("tools/emulator/Emulator").display().to_string()],
        "and it must select its own installation, not the longer one"
    );
}

/// `--toolchain default` follows the existing `default` symlink to what it points at.
#[test]
fn default_selects_through_a_legal_link() {
    let harness = Harness::new();
    let target = harness.register(&REGISTRATIONS[1]);
    harness.register(&REGISTRATIONS[0]);
    harness.set_default_link(REGISTRATIONS[1].name);

    let output = harness.select("default");

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        harness.executed(),
        vec![target.join("tools/emulator/Emulator").display().to_string()],
        "the alias resolves to the linked registration only"
    );
}

// -- selection sources -------------------------------------------------------

/// `HAPX_TOOLCHAIN` shares the resolver, so it is exact-match too, and the priority
/// order among the sources is unchanged.
#[test]
fn environment_selection_is_exact_and_outranked_by_the_argument() {
    let harness = Harness::new();
    let from_environment = harness.register(&REGISTRATIONS[1]);
    harness.register(&REGISTRATIONS[0]);

    let output = harness.run(
        &[
            "emulator",
            "image",
            "list",
            "--all",
            "--device-type",
            "phone",
        ],
        &[("HAPX_TOOLCHAIN", REGISTRATIONS[1].name)],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        harness.executed(),
        vec![
            from_environment
                .join("tools/emulator/Emulator")
                .display()
                .to_string()
        ],
        "the environment value selects by exact name"
    );

    // The explicit argument still wins over the environment value.
    harness.reset_calls();
    let output = harness.run(
        &[
            "--toolchain",
            REGISTRATIONS[0].name,
            "emulator",
            "image",
            "list",
            "--all",
            "--device-type",
            "phone",
        ],
        &[("HAPX_TOOLCHAIN", REGISTRATIONS[1].name)],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(harness.executed().len(), 1);
    assert!(
        harness.executed()[0].contains(REGISTRATIONS[0].name),
        "the argument keeps priority: {:?}",
        harness.executed()
    );
}

/// Project configuration selects by exact name, the local layer still outranks the
/// shared one, and a legacy short prefix left in configuration is a migration error
/// that leaves the file untouched.
#[test]
fn configuration_selection_is_exact_and_never_rewritten_on_failure() {
    let harness = Harness::new();
    let project = harness.as_project();
    harness.register(&REGISTRATIONS[0]);
    let shared = harness.register(&REGISTRATIONS[1]);
    harness.project_config("config.toml", REGISTRATIONS[1].name);

    let output = harness.run(
        &[
            "emulator",
            "image",
            "list",
            "--all",
            "--device-type",
            "phone",
        ],
        &[],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        harness.executed(),
        vec![shared.join("tools/emulator/Emulator").display().to_string()],
        "project configuration still selects"
    );

    // The local layer keeps outranking the shared layer, exactly as before.
    harness.project_config("config.local.toml", REGISTRATIONS[0].name);
    harness.reset_calls();
    let output = harness.run(
        &[
            "emulator",
            "image",
            "list",
            "--all",
            "--device-type",
            "phone",
        ],
        &[],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        harness.executed()[0].contains(REGISTRATIONS[0].name),
        "config.local.toml keeps priority over config.toml: {:?}",
        harness.executed()
    );

    // A legacy short prefix in configuration: actionable migration, no silent match,
    // and the configuration is not repaired behind the user's back.
    let prefix = "api-9";
    harness.project_config("config.toml", prefix);
    fs::remove_file(project.join(".hapx/config.local.toml")).expect("drop the local layer");
    let before = fs::read_to_string(project.join(".hapx/config.toml")).expect("config readable");
    harness.reset_calls();
    let output = harness.run(
        &[
            "emulator",
            "image",
            "list",
            "--all",
            "--device-type",
            "phone",
        ],
        &[],
    );
    let error = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "{error}");
    assert!(
        error.contains("selecting a toolchain by name prefix is no longer supported"),
        "{error}"
    );
    assert!(
        error.contains(REGISTRATIONS[0].name) && error.contains(REGISTRATIONS[1].name),
        "the migration error names the full names to use: {error}"
    );
    assert!(
        harness.executed().is_empty(),
        "a failed selection runs nothing"
    );
    assert_eq!(
        fs::read_to_string(project.join(".hapx/config.toml")).expect("config readable"),
        before,
        "a selection failure must never rewrite configuration"
    );
}

/// A corrupted project configuration is reported, never replaced, and never
/// silently skipped in favour of a lower-priority layer.
#[test]
fn a_corrupted_project_configuration_fails_and_is_never_rewritten() {
    let harness = Harness::new();
    let project = harness.as_project();
    harness.register(&REGISTRATIONS[0]);
    let hapx = project.join(".hapx");
    fs::create_dir_all(&hapx).unwrap();
    let shared = hapx.join("config.toml");
    let original = "important = 'keep'\ntoolchain = [invalid\n";
    fs::write(&shared, original).unwrap();

    let output = harness.run(
        &[
            "toolchain",
            "use",
            REGISTRATIONS[0].name,
            "--save",
            "config",
        ],
        &[],
    );
    let error = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{error}");
    assert!(error.contains("cannot parse"), "{error}");
    assert!(error.contains("config.toml"), "{error}");
    assert_eq!(
        fs::read(&shared).unwrap(),
        original.as_bytes(),
        "a rejected save must leave the file byte-for-byte intact"
    );

    // Resolution refuses to fall back to the home layer and the default link.
    harness.home_override(&project, REGISTRATIONS[0].name);
    let output = harness.run(&["toolchain", "current"], &[]);
    let error = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{error}");
    assert!(error.contains("cannot parse"), "{error}");
}

/// A corrupted user configuration is reported and left intact, while a legitimate
/// save keeps unrelated fields and other projects' overrides.
#[test]
fn corrupted_home_configuration_fails_while_legitimate_saves_preserve_overrides() {
    let harness = Harness::new();
    let project = harness.as_project();
    harness.register(&REGISTRATIONS[0]);
    let config = harness.config_file();
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    let original = "schema_version = 1\nnote = 'keep'\n\n[overrides.'/other']\ntoolchain = 'other-toolchain'\n\n[overrides.'/broken']\ntoolchain = [invalid\n";
    fs::write(&config, original).unwrap();

    let output = harness.run(
        &["toolchain", "use", REGISTRATIONS[0].name, "--save", "home"],
        &[],
    );
    let error = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{error}");
    assert!(error.contains("cannot parse"), "{error}");
    assert_eq!(
        fs::read(&config).unwrap(),
        original.as_bytes(),
        "a rejected save must not erase the other overrides"
    );

    // Repair the file: a legitimate save keeps its unrelated fields and records.
    write(
        &config,
        "schema_version = 1\nnote = 'keep'\n\n[overrides.'/other']\ntoolchain = 'other-toolchain'\n",
    );
    let output = harness.run(
        &["toolchain", "use", REGISTRATIONS[0].name, "--save", "home"],
        &[],
    );
    assert!(output.status.success(), "{}", stderr(&output));

    let saved: toml::Value = fs::read_to_string(&config).unwrap().parse().unwrap();
    assert_eq!(
        saved.get("note").and_then(toml::Value::as_str),
        Some("keep"),
        "an unrelated field survives a legitimate save"
    );
    let overrides = saved
        .get("overrides")
        .and_then(toml::Value::as_table)
        .unwrap();
    assert_eq!(
        overrides
            .get("/other")
            .and_then(|record| record.get("toolchain"))
            .and_then(toml::Value::as_str),
        Some("other-toolchain"),
        "another project's override survives"
    );
    let key = project
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        overrides
            .get(key.as_str())
            .and_then(|record| record.get("toolchain"))
            .and_then(toml::Value::as_str),
        Some(REGISTRATIONS[0].name)
    );
}

/// The `--save home` record and the user-global default both go through the same
/// exact resolver.
#[test]
fn home_override_and_default_layers_select_exactly() {
    let harness = Harness::new();
    let project = harness.as_project();
    let chosen = harness.register(&REGISTRATIONS[2]);
    harness.register(&REGISTRATIONS[0]);
    harness.home_override(&project, REGISTRATIONS[2].name);
    harness.set_default_link(REGISTRATIONS[0].name);

    let output = harness.run(
        &[
            "emulator",
            "image",
            "list",
            "--all",
            "--device-type",
            "phone",
        ],
        &[],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        harness.executed(),
        vec![chosen.join("tools/emulator/Emulator").display().to_string()],
        "the home record still outranks the user-global default"
    );

    // With the home record cleared, the default link layer takes over unchanged.
    write(&harness.config_file(), "schema_version = 1\n");
    harness.reset_calls();
    let output = harness.run(
        &[
            "emulator",
            "image",
            "list",
            "--all",
            "--device-type",
            "phone",
        ],
        &[],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        harness.executed()[0].contains(REGISTRATIONS[0].name),
        "the default link is the next layer: {:?}",
        harness.executed()
    );
}

// -- failure paths -----------------------------------------------------------

/// A prefix that would have resolved uniquely is now rejected, runs nothing, and
// explains the migration.
#[test]
fn a_unique_prefix_fails_without_running_anything() {
    let harness = Harness::new();
    let component = harness.register(&REGISTRATIONS[0]);
    let _ = component;

    let output = harness.select("api-9.9-ide");

    let error = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "{error}");
    assert!(
        error.contains("selecting a toolchain by name prefix is no longer supported"),
        "{error}"
    );
    assert!(error.contains(REGISTRATIONS[0].name), "{error}");
    assert!(error.contains("hapx toolchain list"), "{error}");
    assert!(output.stdout.is_empty(), "stdout stays clean: {error}");
    assert!(harness.executed().is_empty());
}

/// A prefix that spans the whole version string and a wrong-case full name both fail.
#[test]
fn a_long_segment_prefix_and_a_wrong_case_both_fail() {
    let harness = Harness::new();
    harness.register(&REGISTRATIONS[0]);
    harness.register(&REGISTRATIONS[1]);

    let output = harness.select("api-9.9-ide-1");
    let error = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "{error}");
    assert!(error.contains("no longer supported"), "{error}");
    assert!(harness.executed().is_empty());

    let upper = REGISTRATIONS[0].name.to_uppercase();
    let output = harness.select(&upper);
    let error = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "{error}");
    assert!(
        error.contains("case-sensitive"),
        "a case-folded name must be explained as a case miss: {error}"
    );
    assert!(error.contains(REGISTRATIONS[0].name), "{error}");
    assert!(harness.executed().is_empty());

    // An unrelated name at all: the error still states the rule and where to look.
    let output = harness.select("nothing-like-this");
    let error = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "{error}");
    assert!(
        error.contains("exact, case-sensitive registered toolchain name"),
        "{error}"
    );
    assert!(error.contains("hapx toolchain list"), "{error}");
}

/// `default` fails explicitly when the link is missing, dangling, malformed, or
/// points at something that is not a registration, and never falls back.
#[test]
fn every_invalid_default_fails_without_a_fallback() {
    // Missing link: one registration is present, so a fallback would silently work.
    let harness = Harness::new();
    harness.register(&REGISTRATIONS[0]);
    let output = harness.select("default");
    let error = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "{error}");
    assert!(
        error.contains("no user default toolchain is set"),
        "{error}"
    );
    assert!(
        harness.executed().is_empty(),
        "missing default must not fall back"
    );

    // Dangling link: the target registration is gone.
    let harness = Harness::new();
    harness.register(&REGISTRATIONS[0]);
    harness.set_default_link("api-0.0-ide-0.0");
    let output = harness.select("default");
    let error = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "{error}");
    assert!(
        error.contains("default toolchain 'api-0.0-ide-0.0' is not registered"),
        "{error}"
    );
    assert!(harness.executed().is_empty());

    // Points at an entry that is on disk but is not a registration.
    let harness = Harness::new();
    harness.register(&REGISTRATIONS[0]);
    fs::create_dir_all(harness.registry().join("stray-entry")).unwrap();
    harness.set_default_link("stray-entry");
    let output = harness.select("default");
    let error = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "{error}");
    assert!(
        error.contains("default toolchain 'stray-entry' is not registered"),
        "{error}"
    );
    assert!(harness.executed().is_empty());

    // Malformed: an absolute target instead of a bare registered name.
    let harness = Harness::new();
    harness.register(&REGISTRATIONS[0]);
    std::os::unix::fs::symlink(
        Path::new("/tmp/anywhere"),
        harness.registry().join("default"),
    )
    .expect("absolute default link");
    let output = harness.select("default");
    let error = stderr(&output);
    assert!(
        !output.status.success(),
        "an arbitrary link target must fail: {error}"
    );
    assert!(
        error.contains("must point to a registered toolchain by name"),
        "{error}"
    );
    assert!(harness.executed().is_empty());

    // Malformed: not a symbolic link at all stays a store fault, not a bad selection.
    let harness = Harness::new();
    harness.register(&REGISTRATIONS[0]);
    fs::write(harness.registry().join("default"), "not a link").unwrap();
    let output = harness.select("default");
    let error = stderr(&output);
    assert!(error.contains("is not a symbolic link"), "{error}");
    assert_eq!(
        output.status.code(),
        Some(1),
        "a corrupted store stays a runtime error, not a usage error: {error}"
    );
    assert!(harness.executed().is_empty());
}

/// A registration whose external installation is gone keeps its diagnosable `missing`
/// status in the listing and reports that status clearly when it is selected.
#[test]
fn a_registration_with_a_missing_installation_stays_diagnosable() {
    // A dangling component link is what a real store keeps once the external
    // installation is uninstalled; the registration itself is still discoverable.
    let harness = Harness::new();
    harness.register_with_missing_installation(&REGISTRATIONS[0]);

    let listing = harness.run(&["toolchain", "list"], &[]);
    assert!(listing.status.success(), "{}", stderr(&listing));
    let listed = stdout(&listing);
    assert!(
        listed.contains(REGISTRATIONS[0].name) && listed.contains("missing"),
        "the registry keeps the missing state visible: {listed}"
    );

    let output = harness.select(REGISTRATIONS[0].name);
    let error = stderr(&output);
    assert!(
        !output.status.success(),
        "using a registration whose installation is gone has to fail: {error}"
    );
    assert!(error.contains("installation is missing"), "{error}");
    assert!(error.contains(REGISTRATIONS[0].name), "{error}");
    assert!(harness.executed().is_empty(), "nothing external runs");
}

/// A registry directory that cannot be read is a store fault, not a bad name.
#[test]
fn an_unreadable_registry_is_not_reported_as_a_selection_error() {
    let harness = Harness::new();
    fs::remove_dir_all(harness.registry()).expect("no registry directory");
    // Point the registry at a file, so reading it as a directory fails.
    fs::write(harness.registry(), "not a directory").unwrap();

    let output = harness.select(REGISTRATIONS[0].name);
    let error = stderr(&output);
    assert!(
        !output.status.success(),
        "an unreadable registry has to fail: {error}"
    );
    assert!(
        !error.contains("was not found"),
        "the store fault must not be dressed up as an unknown name: {error}"
    );
    assert_eq!(output.status.code(), Some(1), "{error}");
    assert!(harness.executed().is_empty());
}

// -- completion --------------------------------------------------------------

/// Ask the real binary for the candidate values of an option or positional argument.
///
/// This reproduces the protocol `hapx shellenv` installs. The zsh adapter calls
/// `<hapx> -- <words>`, where `words[0]` is the program name and `CURRENT` is the
/// 1-based position of the word under completion, and it exports
/// `_CLAP_COMPLETE_INDEX = CURRENT - 1`. The leading `--` is the escape value
/// `clap_complete` strips before it reads the words, so the index counts within
/// `words`, program name included — the position of `current` there.
fn complete(harness: &Harness, words_before_current: &[&str], current: &str) -> Vec<String> {
    let mut words = vec!["hapx".to_owned()];
    words.extend(words_before_current.iter().map(|word| (*word).to_owned()));
    words.push(current.to_owned());
    let index = words.len() - 1;
    let mut arguments = vec!["--".to_owned()];
    arguments.extend(words.iter().cloned());
    let output = Command::new(env!("CARGO_BIN_EXE_hapx"))
        .args(&arguments)
        .current_dir(harness.cwd.path())
        .env("HAPX_HOME", harness.home.path())
        .env("COMPLETE", "zsh")
        .env("_CLAP_COMPLETE_INDEX", index.to_string())
        .env_remove("HAPX_CONFIG_DIR")
        .env_remove("HAPX_DATA_DIR")
        .env_remove("HAPX_CACHE_DIR")
        .env_remove("HAPX_STATE_DIR")
        .env_remove("HAPX_RUNTIME_DIR")
        .env_remove("HAPX_TOOLCHAIN")
        .output()
        .expect("completion request should run");
    assert!(
        output.status.success(),
        "completion should succeed: {}",
        stderr(&output)
    );
    stdout(&output)
        .lines()
        .map(|line| line.split(':').next().unwrap_or(line).to_owned())
        .collect()
}

/// Completion offers every selectable full name plus the legal `default` alias,
/// narrows by the typed text, and the narrowed prefix still cannot be resolved.
#[test]
fn completion_offers_the_selectable_set_and_filters_by_typed_text() {
    let harness = Harness::new();
    harness.register_all();
    harness.set_default_link(REGISTRATIONS[0].name);
    let expected = [
        "api-9.9-ide-1.0",
        "api-9.9.1-clt-2.0",
        "studio-canary",
        "default",
    ];

    assert_eq!(
        complete(&harness, &["--toolchain"], ""),
        expected,
        "the offer is exactly the set the resolver accepts"
    );
    assert_eq!(
        complete(&harness, &["--toolchain"], "api-9.9"),
        ["api-9.9-ide-1.0", "api-9.9.1-clt-2.0"],
        "the typed text filters the offer"
    );

    // Filtering by prefix is display only: the same prefix is rejected at execution.
    let output = harness.select("api-9.9");
    let error = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "{error}");
    assert!(error.contains("no longer supported"), "{error}");
}

/// A missing or malformed `default` link disappears from the offer, matching the
/// resolver, while the registrations stay completable.
#[test]
fn completion_tracks_the_default_link_legality() {
    let harness = Harness::new();
    harness.register_all();
    let registrations = ["api-9.9-ide-1.0", "api-9.9.1-clt-2.0", "studio-canary"];

    assert_eq!(complete(&harness, &["--toolchain"], ""), registrations);
    fs::write(harness.registry().join("default"), "not a link").unwrap();
    assert_eq!(
        complete(&harness, &["--toolchain"], ""),
        registrations,
        "a malformed default is not offered, and must not swallow the rest"
    );
}

/// The management subcommands still complete registrations only: `default` is a
/// selection alias they cannot resolve, so offering it would suggest a failure.
/// clap also lists the options available at that position, so only the name
/// candidates and the absence of `default` are asserted.
#[test]
fn management_completion_offers_registrations_only() {
    let harness = Harness::new();
    harness.register_all();
    harness.set_default_link(REGISTRATIONS[0].name);

    let candidates = complete(&harness, &["toolchain", "view"], "");
    for name in ["api-9.9-ide-1.0", "api-9.9.1-clt-2.0", "studio-canary"] {
        assert!(
            candidates.iter().any(|candidate| candidate == name),
            "the `toolchain view` positional offers the registration {name}: {candidates:?}"
        );
    }
    assert!(
        !candidates.iter().any(|candidate| candidate == "default"),
        "`default` belongs to the global selection, not to `toolchain view`: {candidates:?}"
    );
}

/// The management subcommands keep their own prefix interface.
#[test]
fn the_management_prefix_interface_is_unchanged() {
    let harness = Harness::new();
    harness.register(&REGISTRATIONS[0]);

    // A unique prefix still resolves a management command.
    let output = harness.run(&["toolchain", "view", "api-9.9-ide"], &[]);
    assert!(
        output.status.success(),
        "`toolchain view` still accepts a unique prefix: {}",
        stderr(&output)
    );

    // An ambiguous prefix still reports ambiguity rather than a migration note.
    harness.register(&REGISTRATIONS[1]);
    let output = harness.run(&["toolchain", "view", "api-9.9"], &[]);
    let error = stderr(&output);
    assert!(!output.status.success(), "{error}");
    assert!(error.contains("is ambiguous"), "{error}");
    assert!(
        !error.contains("no longer supported"),
        "the management contract was not changed by : {error}"
    );
}

/// The help text states the exact-name rule and no longer introduces prefix selection.
#[test]
fn global_help_documents_exact_case_sensitive_names() {
    let harness = Harness::new();
    for command in [
        vec!["--help"],
        vec!["build", "--help"],
        vec!["run", "--help"],
        vec!["check", "--help"],
    ] {
        let output = harness.run(&command, &[]);
        assert!(output.status.success(), "{command:?}");
        let help = stdout(&output);
        assert!(
            help.contains("--toolchain <NAME>"),
            "{command:?} must show the NAME placeholder:\n{help}"
        );
        assert!(
            help.contains("exact, case-sensitive registered name"),
            "{command:?} must state the matching rule:\n{help}"
        );
        assert!(
            help.contains("hapx toolchain list"),
            "{command:?} must say where the names come from:\n{help}"
        );
        assert!(
            !help.contains("<PREFIX>") && !help.contains("by name prefix"),
            "{command:?} must not introduce prefix selection:\n{help}"
        );
    }
}
