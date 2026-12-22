// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! End-to-end `hapx fmt` contract.
//!
//! Every fixture is a temporary HarmonyOS project and a temporary `HAPX_HOME`;
//! no SDK, toolchain, device or network is consulted. The process tests cover
//! selection (project root, module, explicit path, `--all`, `--project-path`,
//! `-C`), the three backends plus declarations and JSONC, check/list, default
//! write, idempotence, permissions, Unicode/CRLF/BOM, symlink refusal and the
//! stable project-relative listing.

#[path = "support/coverage_process.rs"]
mod coverage_process;

use std::{
    fs,
    path::{Path, PathBuf},
    process::Output,
};

struct Fixture {
    _directory: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
}

impl Fixture {
    fn bare() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("project");
        let home = directory.path().join("home");
        fs::create_dir_all(&home).unwrap();
        Self {
            _directory: directory,
            root,
            home,
        }
    }

    fn new() -> Self {
        let fixture = Self::bare();
        fixture.write(
            "build-profile.json5",
            "{ modules: [ { name: 'entry', srcPath: './entry' }, { name: 'shared', srcPath: './libs/shared' } ] }\n",
        );
        fixture.write("entry/src/main/ets/Index.ets", "const value   =   1;\n");
        fixture.write("entry/src/main/module.json5", "{module:{type:'entry'}}\n");
        fixture.write(
            "entry/src/main/resources/base/element/string.json",
            "{\"string\":[{\"name\":\"x\",\"value\":\"y\"}]}\n",
        );
        fixture.write(
            "entry/src/main/resources/base/element/string.xml",
            "<resources><string name=\"x\">hi</string></resources>\n",
        );
        fixture.write("libs/shared/src/main/ets/Util.ts", "const util:number=1;\n");
        fixture.write("AppScope/app.json5", "{app:{bundleName:'demo'}}\n");
        fixture.write("oh-package.json5", "{name:'fixture'}\n");
        fixture.write("code-linter.json5", "{}\n");
        fixture.write("hvigorfile.ts", "const build=1;\n");
        fixture.write("hvigor/hvigor-config.json5", "{}\n");
        fixture.write("docs/notes.json", "{\"b\":2}\n");
        fixture
    }

    fn write(&self, relative: &str, contents: &str) {
        let path = self.root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    fn read(&self, relative: &str) -> String {
        fs::read_to_string(self.root.join(relative)).unwrap()
    }

    fn bytes(&self, relative: &str) -> Vec<u8> {
        fs::read(self.root.join(relative)).unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_in(&self.root, args)
    }

    fn run_in(&self, cwd: &Path, args: &[&str]) -> Output {
        let mut command = coverage_process::hapx();
        command
            .arg("--color")
            .arg("never")
            .args(args)
            .current_dir(cwd)
            .env("HAPX_HOME", &self.home)
            .env_remove("HAPX_TOOLCHAIN")
            .env_remove("HAPX_CONFIG_DIR")
            .env_remove("HAPX_DATA_DIR")
            .env_remove("HAPX_CACHE_DIR")
            .env_remove("HAPX_STATE_DIR")
            .env_remove("HAPX_RUNTIME_DIR")
            .stdin(std::process::Stdio::null());
        command.output().expect("hapx fmt should start")
    }

    fn temporary_files(&self) -> Vec<PathBuf> {
        fn visit(directory: &Path, found: &mut Vec<PathBuf>) {
            let Ok(entries) = fs::read_dir(directory) else {
                return;
            };
            for entry in entries {
                let entry = entry.unwrap();
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    visit(&path, found);
                } else if path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().contains(".hapx-fmt-"))
                {
                    found.push(path);
                }
            }
        }

        let mut found = Vec::new();
        visit(&self.root, &mut found);
        found
    }

    fn root_str(&self) -> &str {
        self.root.to_str().unwrap()
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

/// A project-relative listing spells `/` on every platform. The CLI prints the
/// native separator, so compare listings after normalizing only that byte.
fn slash_paths(text: String) -> String {
    text.replace('\\', "/")
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

// ---------------------------------------------------------------------------
// Selection and writing
// ---------------------------------------------------------------------------

#[test]
fn project_root_default_formats_modules_and_root_configuration_only() {
    let fixture = Fixture::new();
    let docs_before = fixture.bytes("docs/notes.json");

    let output = fixture.run(&["fmt", "--quiet"]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        fixture.read("entry/src/main/ets/Index.ets"),
        "const value = 1;\n"
    );
    assert_eq!(fixture.bytes("docs/notes.json"), docs_before);
    assert!(!fixture.read("build-profile.json5").contains("modules: [ {"));
    assert!(
        !fixture
            .read("AppScope/app.json5")
            .contains("bundleName:'demo'")
    );
    assert!(fixture.temporary_files().is_empty());

    let clean = fixture.run(&["fmt", "--check", "--quiet"]);
    assert!(clean.status.success(), "{}", stderr(&clean));
}

#[test]
fn module_and_explicit_path_selections_are_narrow() {
    let fixture = Fixture::new();
    let entry_before = fixture.bytes("entry/src/main/ets/Index.ets");
    let root_profile_before = fixture.bytes("build-profile.json5");

    let shared = fixture.run(&["fmt", "--modules", "shared", "--quiet"]);
    assert!(shared.status.success(), "{}", stderr(&shared));
    assert_eq!(
        fixture.read("libs/shared/src/main/ets/Util.ts"),
        "const util: number = 1;\n"
    );
    assert_eq!(fixture.bytes("entry/src/main/ets/Index.ets"), entry_before);
    assert_eq!(fixture.bytes("build-profile.json5"), root_profile_before);

    let explicit = fixture.run_in(
        &fixture.root.join("entry"),
        &["fmt", "src/main/ets/Index.ets", "--quiet"],
    );
    assert!(explicit.status.success(), "{}", stderr(&explicit));
    assert_eq!(
        fixture.read("entry/src/main/ets/Index.ets"),
        "const value = 1;\n"
    );
    assert!(
        fixture
            .read("entry/src/main/module.json5")
            .contains("{module:{type:'entry'}}")
    );
}

#[test]
fn all_repeated_and_comma_modules_cover_their_ranges() {
    let fixture = Fixture::new();

    let all = fixture.run(&["fmt", "--all", "--quiet"]);
    assert!(all.status.success(), "{}", stderr(&all));
    assert_eq!(fixture.read("docs/notes.json"), "{\n  \"b\": 2\n}\n");

    let fixture = Fixture::new();
    let repeated = fixture.run(&[
        "fmt",
        "--modules",
        "entry",
        "--modules",
        "shared",
        "--quiet",
    ]);
    assert!(repeated.status.success(), "{}", stderr(&repeated));
    assert_eq!(
        fixture.read("entry/src/main/ets/Index.ets"),
        "const value = 1;\n"
    );
    assert_eq!(
        fixture.read("libs/shared/src/main/ets/Util.ts"),
        "const util: number = 1;\n"
    );
    assert!(fixture.read("build-profile.json5").contains("modules: [ {"));
}

#[test]
fn project_path_and_directory_are_equivalent_global_entry_points() {
    let fixture = Fixture::new();
    let outside = tempfile::tempdir().unwrap();

    let explicit = fixture.run_in(
        outside.path(),
        &[
            "fmt",
            "--project-path",
            fixture.root_str(),
            "--modules",
            "entry",
            "--quiet",
        ],
    );
    assert!(explicit.status.success(), "{}", stderr(&explicit));
    assert_eq!(
        fixture.read("entry/src/main/ets/Index.ets"),
        "const value = 1;\n"
    );

    let fixture = Fixture::new();
    let changed_directory = fixture.run_in(
        outside.path(),
        &[
            "-C",
            fixture.root_str(),
            "fmt",
            "--modules",
            "entry",
            "--quiet",
        ],
    );
    assert!(
        changed_directory.status.success(),
        "{}",
        stderr(&changed_directory)
    );
    assert_eq!(
        fixture.read("entry/src/main/ets/Index.ets"),
        "const value = 1;\n"
    );
}

#[test]
fn check_and_list_are_zero_write_and_the_list_is_stable() {
    let fixture = Fixture::new();
    let before = ["build-profile.json5", "entry/src/main/ets/Index.ets"]
        .map(|path| (path, fixture.bytes(path)));

    let listed = fixture.run(&["fmt", "--check", "--list-different"]);
    assert_eq!(listed.status.code(), Some(1));
    let expected = [
        "AppScope/app.json5",
        "build-profile.json5",
        "entry/src/main/ets/Index.ets",
        "entry/src/main/module.json5",
        "entry/src/main/resources/base/element/string.json",
        "entry/src/main/resources/base/element/string.xml",
        "hvigorfile.ts",
        "libs/shared/src/main/ets/Util.ts",
        "oh-package.json5",
    ]
    .join("\n")
        + "\n";
    assert_eq!(slash_paths(stdout(&listed)), expected);
    assert!(stderr(&listed).contains("not formatted"));

    let repeated = fixture.run(&["fmt", "--check", "--list-different"]);
    assert_eq!(slash_paths(stdout(&repeated)), expected);

    for (path, contents) in before {
        assert_eq!(fixture.bytes(path), contents, "{path} must not change");
    }

    let list_only = fixture.run(&["fmt", "--list-different"]);
    assert_eq!(list_only.status.code(), Some(1));
    assert_eq!(slash_paths(stdout(&list_only)), expected);

    let check_only = fixture.run(&["fmt", "--check"]);
    assert_eq!(check_only.status.code(), Some(1));
    assert!(stdout(&check_only).is_empty());
    assert!(fixture.temporary_files().is_empty());
}

#[test]
fn check_is_clean_after_a_write_and_quiet_keeps_errors() {
    let fixture = Fixture::new();
    let write = fixture.run(&["fmt", "--quiet"]);
    assert!(write.status.success(), "{}", stderr(&write));
    assert!(stdout(&write).is_empty());
    assert!(stderr(&write).is_empty());

    let clean = fixture.run(&["fmt", "--check", "--list-different", "--quiet"]);
    assert!(clean.status.success(), "{}", stderr(&clean));
    assert!(stdout(&clean).is_empty());
    assert!(stderr(&clean).is_empty());

    fixture.write("entry/src/main/ets/Index.ets", "const value=2;\n");
    let dirty = fixture.run(&["fmt", "--check", "--quiet"]);
    assert_eq!(dirty.status.code(), Some(1));
    assert!(stdout(&dirty).is_empty());
    assert!(stderr(&dirty).contains("not formatted"));
    assert!(!stderr(&dirty).contains("Finished"));
}

#[test]
fn verbose_reports_selection_and_every_change_on_stderr() {
    let fixture = Fixture::new();

    let output = fixture.run(&["fmt", "--check", "--list-different", "--verbose"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(slash_paths(stdout(&output)).contains("entry/src/main/ets/Index.ets"));
    let errors = slash_paths(stderr(&output));
    assert!(errors.contains("selection:"), "{errors}");
    assert!(errors.contains("project root"), "{errors}");
    assert!(
        errors.contains("would reformat entry/src/main/ets/Index.ets"),
        "{errors}"
    );
}

// ---------------------------------------------------------------------------
// Backends, boundaries and safety
// ---------------------------------------------------------------------------

#[test]
fn all_backends_and_declaration_files_are_formatted_then_idempotent() {
    let fixture = Fixture::new();
    fixture.write("entry/src/main/ets/Types.d.ts", "type Value={a:number};\n");
    fixture.write("entry/src/main/ets/Legacy.js", "const value=1;\n");
    fixture.write(
        "entry/src/main/resources/base/profile/rawfile.jsonc",
        "{\"a\":1, // note\n}\n",
    );

    let output = fixture.run(&["fmt", "--modules", "entry", "--quiet"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        fixture.read("entry/src/main/ets/Types.d.ts"),
        "type Value = { a: number };\n"
    );
    assert_eq!(
        fixture.read("entry/src/main/ets/Legacy.js"),
        "const value = 1;\n"
    );
    assert!(
        fixture
            .read("entry/src/main/resources/base/profile/rawfile.jsonc")
            .contains("// note")
    );

    let again = fixture.run(&["fmt", "--check", "--modules", "entry", "--quiet"]);
    assert!(again.status.success(), "{}", stderr(&again));
    assert!(fixture.temporary_files().is_empty());
}

#[test]
fn unicode_crlf_and_bom_are_preserved() {
    let fixture = Fixture::new();
    fixture.write(
        "entry/src/main/ets/Ünïcode 文件.ets",
        "\u{feff}const value=1;\r\n",
    );
    fixture.write(
        "entry/src/main/module.json5",
        "\u{feff}{module:{type:'entry'}}\r\n",
    );

    let output = fixture.run(&["fmt", "--modules", "entry", "--quiet"]);
    assert!(output.status.success(), "{}", stderr(&output));

    let source = fixture.read("entry/src/main/ets/Ünïcode 文件.ets");
    assert!(source.starts_with('\u{feff}'), "{source:?}");
    assert_eq!(source, "\u{feff}const value = 1;\r\n");
    let config = fixture.read("entry/src/main/module.json5");
    assert!(config.starts_with('\u{feff}'), "{config:?}");
    assert!(!config.replace("\r\n", "").contains('\n'), "{config:?}");

    let again = fixture.run(&["fmt", "--check", "--modules", "entry", "--quiet"]);
    assert!(again.status.success(), "{}", stderr(&again));
}

#[cfg(unix)]
#[test]
fn writing_preserves_permissions() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = Fixture::new();
    let path = fixture.root.join("entry/src/main/ets/Index.ets");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();

    let output = fixture.run(&["fmt", "--modules", "entry", "--quiet"]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
}

#[cfg(unix)]
#[test]
fn a_read_only_file_is_refused_without_replacing_it() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = Fixture::new();
    let path = fixture.root.join("entry/src/main/ets/Index.ets");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
    let before = fixture.bytes("entry/src/main/ets/Index.ets");

    let output = fixture.run(&["fmt", "--modules", "entry", "--quiet"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("read-only"), "{}", stderr(&output));
    assert_eq!(fixture.bytes("entry/src/main/ets/Index.ets"), before);
    assert!(fixture.temporary_files().is_empty());
}

#[cfg(unix)]
#[test]
fn a_symlink_selected_as_path_is_refused() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    let outside = fixture._directory.path().join("outside.ets");
    fs::write(&outside, b"outside\n").unwrap();
    let path = fixture.root.join("entry/src/main/ets/Index.ets");
    fs::remove_file(&path).unwrap();
    symlink(&outside, &path).unwrap();

    let output = fixture.run(&["fmt", "entry/src/main/ets/Index.ets"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("symbolic link"),
        "{}",
        stderr(&output)
    );
    assert_eq!(fs::read(&outside).unwrap(), b"outside\n");
    assert!(fixture.temporary_files().is_empty());
}

#[test]
fn a_large_project_lists_deterministically_and_becomes_clean() {
    let fixture = Fixture::bare();
    fixture.write(
        "build-profile.json5",
        "{ modules: [{ name: 'entry', srcPath: './entry' }] }\n",
    );
    for index in 0..200 {
        fixture.write(
            &format!("entry/src/main/ets/File{index:03}.ets"),
            &format!("const value{index}=1;\n"),
        );
    }

    let first = fixture.run(&["fmt", "--modules", "entry", "--check", "--list-different"]);
    let second = fixture.run(&["fmt", "--modules", "entry", "--check", "--list-different"]);
    assert_eq!(first.status.code(), Some(1));
    assert_eq!(stdout(&first), stdout(&second));
    let listed = slash_paths(stdout(&first));
    let lines = listed.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 200);
    assert_eq!(lines[0], "entry/src/main/ets/File000.ets");
    assert_eq!(lines[199], "entry/src/main/ets/File199.ets");

    let write = fixture.run(&["fmt", "--modules", "entry", "--quiet"]);
    assert!(write.status.success(), "{}", stderr(&write));
    let clean = fixture.run(&["fmt", "--modules", "entry", "--check", "--quiet"]);
    assert!(clean.status.success(), "{}", stderr(&clean));
    assert!(fixture.temporary_files().is_empty());
}

#[test]
fn no_matching_files_is_a_clean_success() {
    let fixture = Fixture::new();
    fixture.write(
        "build-profile.json5",
        "{ modules: [{ name: 'empty', srcPath: './empty' }] }\n",
    );
    fs::create_dir_all(fixture.root.join("empty")).unwrap();

    let output = fixture.run(&["fmt", "--modules", "empty", "--quiet"]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).is_empty());
    assert!(stderr(&output).is_empty());
}

#[test]
fn module_targets_config_and_bad_candidates_are_rejected_without_writes() {
    let fixture = Fixture::new();
    fixture.write("entry/src/main/ets/Bad.ets", "const broken: number = ;\n");
    let good_before = fixture.bytes("entry/src/main/ets/Index.ets");
    let bad_before = fixture.bytes("entry/src/main/ets/Bad.ets");

    let target = fixture.run(&["fmt", "--modules", "entry@default"]);
    assert_eq!(target.status.code(), Some(1));
    assert!(
        stderr(&target).contains("without @target"),
        "{}",
        stderr(&target)
    );

    let config = fixture.run(&["fmt", "--config", "style.json5"]);
    assert_eq!(config.status.code(), Some(2));

    let product = fixture.run(&["fmt", "--product", "default"]);
    assert_eq!(product.status.code(), Some(2));

    let bad = fixture.run(&["fmt", "--modules", "entry", "--quiet"]);
    assert_eq!(bad.status.code(), Some(1));
    assert!(
        stderr(&bad).contains("cannot format 1 file(s)"),
        "{}",
        stderr(&bad)
    );
    assert_eq!(fixture.bytes("entry/src/main/ets/Index.ets"), good_before);
    assert_eq!(fixture.bytes("entry/src/main/ets/Bad.ets"), bad_before);
    assert!(fixture.temporary_files().is_empty());
    assert!(!fixture.root.join("hapx-fmt.json5").exists());
}

#[test]
fn project_path_combines_with_an_explicit_relative_path() {
    let fixture = Fixture::new();
    let before = fixture.bytes("entry/src/main/module.json5");

    let output = fixture.run_in(
        &fixture.root.join("entry"),
        &[
            "fmt",
            "--project-path",
            fixture.root_str(),
            "src/main/ets/Index.ets",
            "--quiet",
        ],
    );

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        fixture.read("entry/src/main/ets/Index.ets"),
        "const value = 1;\n"
    );
    assert_eq!(fixture.bytes("entry/src/main/module.json5"), before);
}

#[test]
fn help_registers_the_contract_and_conflicts_are_usage_errors() {
    let fixture = Fixture::new();

    let help = fixture.run(&["fmt", "--help"]);
    assert!(help.status.success());
    let text = stdout(&help);
    for flag in [
        "--project-path",
        "--modules",
        "--all",
        "--check",
        "--list-different",
    ] {
        assert!(text.contains(flag), "{flag} missing from help");
    }
    assert!(text.contains("[PATH]..."));

    for args in [
        &["fmt", "--all", "--modules", "entry"][..],
        &["fmt", "entry", "--all"][..],
        &["fmt", "entry", "--modules", "entry"][..],
    ] {
        let output = fixture.run(args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(
            stderr(&output).contains("cannot be used with"),
            "{args:?}: {}",
            stderr(&output)
        );
    }
}

/// `--lang ets-static` is an explicit grammar selection, not an extension
/// change: the same `.ets` source is validated by the static parser (which
/// accepts a character literal) while the default path still formats it under
/// ArkTS 1.1 (which does not). `arkts` restores the default explicitly.
#[test]
fn explicit_lang_ets_static_selects_the_static_grammar_for_ets_sources() {
    let fixture = Fixture::new();
    fixture.write(
        "entry/src/main/ets/Index.ets",
        "const initial: char = c'a'\n",
    );

    let default = fixture.run(&["fmt", "entry/src/main/ets/Index.ets"]);
    assert!(
        !default.status.success(),
        "the ordinary `.ets` path keeps ArkTS 1.1, which has no character literal: {}",
        stderr(&default)
    );
    assert!(
        stderr(&default).contains("Index.ets"),
        "the refusal names the document: {}",
        stderr(&default)
    );

    let forced_static = fixture.run(&[
        "--lang",
        "ets-static",
        "fmt",
        "entry/src/main/ets/Index.ets",
    ]);
    assert!(
        forced_static.status.success(),
        "the explicit static selection formats the character literal: {}",
        stderr(&forced_static)
    );
    let formatted = fixture.read("entry/src/main/ets/Index.ets");
    assert!(formatted.contains("c'a'"));

    let static_check = fixture.run(&[
        "--lang",
        "ets-static",
        "fmt",
        "--check",
        "entry/src/main/ets/Index.ets",
    ]);
    assert!(
        static_check.status.success(),
        "the written static source is clean for the explicit static grammar: {}",
        stderr(&static_check)
    );

    let forced_arkts = fixture.run(&[
        "--lang",
        "arkts",
        "fmt",
        "--check",
        "entry/src/main/ets/Index.ets",
    ]);
    assert!(
        !forced_arkts.status.success(),
        "an explicit arkts selection restores the ArkTS 1.1 path"
    );
    assert!(
        stderr(&forced_arkts).contains("Index.ets"),
        "the refusal names the document it could not format: {}",
        stderr(&forced_arkts)
    );
    assert!(
        stdout(&forced_arkts).is_empty(),
        "a failed check prints no changed-path listing: {}",
        stdout(&forced_arkts)
    );
    assert_eq!(
        fixture.read("entry/src/main/ets/Index.ets"),
        formatted,
        "--check never writes"
    );
}

/// A `build-profile.json5` product that declares `arkTSVersion: "1.2"` selects
/// the static ETS grammar without any CLI flag. `--lang arkts` remains the
/// explicit override and restores ArkTS 1.1 for the same project.
#[test]
fn a_static_ets_product_selects_the_static_grammar_without_a_cli_flag() {
    let fixture = Fixture::new();
    fixture.write(
        "build-profile.json5",
        "{ modules: [ { name: 'entry', srcPath: './entry' }, { name: 'shared', srcPath: './libs/shared' } ], \
         products: [ { name: 'default', modules: ['entry'], arkTSVersion: '1.2' } ] }\n",
    );
    fixture.write(
        "entry/src/main/ets/Index.ets",
        "const initial: char = c'a'\n",
    );

    let project_default = fixture.run(&["fmt", "--check", "entry/src/main/ets/Index.ets"]);
    assert!(
        project_default.status.success(),
        "the project declaration selects static ETS, which accepts the character literal: {}",
        stderr(&project_default)
    );

    let forced_arkts = fixture.run(&["--lang", "arkts", "fmt", "entry/src/main/ets/Index.ets"]);
    assert!(
        !forced_arkts.status.success(),
        "the explicit CLI mode overrides the project declaration with ArkTS 1.1: {}",
        stderr(&forced_arkts)
    );
    assert!(
        stderr(&forced_arkts).contains("Index.ets"),
        "the refusal names the document: {}",
        stderr(&forced_arkts)
    );

    let after_override = fixture.run(&["fmt", "--check", "entry/src/main/ets/Index.ets"]);
    assert!(
        after_override.status.success(),
        "without the override the project declaration still selects static ETS: {}",
        stderr(&after_override)
    );
}
