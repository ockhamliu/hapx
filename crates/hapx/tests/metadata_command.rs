// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

#![cfg(unix)]

//! `hapx metadata` end-to-end: the document, the selection rules, the streams,
//! the failure mapping and the no-side-effect contract.
//!
//! Every fixture is a temporary HarmonyOS project plus a temporary `HAPX_HOME`
//! and a `PATH` containing only recording shell scripts. The command must not
//! need a toolchain, SDK, device, network, installed dependency or build
//! output, so the suite proves the negative: no script runs, `HAPX_HOME` is
//! never created, and the project tree is byte-for-byte unchanged.
//!
//! Coverage follows the repository contract:
//! * success — an unbuilt root package + entry + HAR + HSP with two products,
//!   multiple targets and normal/dev/alias declarations, compared as a complete
//!   JSON snapshot, plus `-C` at the root, a module and a nested directory;
//! * boundary — empty module, no package files, missing `AppScope/app.json5`,
//!   Unicode/space paths, symlinks, unknown module kinds, explicit selection,
//!   de-duplication, `module@target`, and the output-mode combinations;
//! * failure — corrupt JSON5, wrong types, duplicate module names, an escaping
//!   `srcPath`, unreadable files, no project, bad jq and a jq runtime error. A
//!   failure always leaves stdout empty;
//! * cleanup — temporary fixtures drop automatically; the project tree and the
//!   home directory are asserted untouched.

#[path = "support/coverage_process.rs"]
mod coverage_process;

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::Output,
};

use serde_json::{Value, json};

const BUILD_PROFILE: &str = r#"{
  app: {
    signingConfigs: [
      {
        name: "release",
        material: {
          certpath: "./secret.cer",
          keyPassword: "sample-secret",
          storePassword: "sample-secret"
        }
      }
    ],
    products: [
      {
        name: "default",
        signingConfig: "release",
        compileSdkVersion: "6.0.0(20)",
        compatibleSdkVersion: "5.0.0(12)",
        targetSdkVersion: "6.0.0(20)"
      },
      { name: "tablet", targetSdkVersion: "6.0.1(21)" }
    ]
  },
  modules: [
    {
      name: "entry",
      srcPath: "./entry",
      targets: [{ name: "default" }, { name: "ohosTest" }]
    },
    {
      name: "library",
      srcPath: "./library",
      targets: [{ name: "default", applyToProducts: ["default"] }]
    },
    {
      name: "shared",
      srcPath: "./shared",
      targets: [{ name: "default", applyToProducts: ["tablet", "default"] }]
    }
  ]
}
"#;

const APP_SCOPE: &str = r#"{
  app: {
    bundleName: "com.example.metadata",
    versionCode: 42,
    versionName: "2.3.4",
    vendor: "example"
  }
}
"#;

const ROOT_PACKAGE: &str = r#"{
  name: "metadata-app",
  version: "1.0.0",
  dependencies: { "dayjs": "^1.11.11" },
  devDependencies: { "@ohos/hypium": "1.0.19" }
}
"#;

const ENTRY_PACKAGE: &str = r#"{
  name: "entry",
  version: "1.0.0",
  dependencies: {
    "library": "file:../library",
    "@scope/utils": "npm:@scope/real-utils@^2.0.0"
  },
  devDependencies: { "@ohos/hypium": "1.0.19" }
}
"#;

const LIBRARY_PACKAGE: &str = r#"{ name: "library" }"#;

const ENTRY_MANIFEST: &str = r#"{
  module: {
    name: "entry",
    type: "entry",
    srcEntry: "./ets/entryability/EntryAbility.ets",
    deviceTypes: ["phone", "tablet"]
  }
}
"#;

const LIBRARY_MANIFEST: &str = r#"{ module: { name: "library", type: "har" } }"#;

const SHARED_MANIFEST: &str = r#"{ module: { name: "shared", type: "shared" } }"#;

const MODULE_BUILD_PROFILE: &str = r#"{ apiType: "stageMode", buildOption: {} }"#;

/// Scripts that would be found if the command resolved and ran an external
/// tool. Each appends its name to the call log, so the log existing is the
/// failure signal.
const RECORDED_COMMANDS: [&str; 9] = [
    "hvigorw",
    "hvigor",
    "node",
    "java",
    "ohpm",
    "hdc",
    "hdc_std",
    "bm",
    "sign-tool",
];

struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    /// The canonical multi-module project described by the module constants.
    fn new() -> Self {
        let fixture = Self {
            root: tempfile::tempdir().unwrap(),
        };
        fixture.install_recorders();
        let project = fixture.project();
        fs::create_dir_all(&project).unwrap();
        fixture.write("build-profile.json5", BUILD_PROFILE);
        fixture.write("AppScope/app.json5", APP_SCOPE);
        fixture.write("oh-package.json5", ROOT_PACKAGE);
        for (module, manifest) in [
            ("entry", ENTRY_MANIFEST),
            ("library", LIBRARY_MANIFEST),
            ("shared", SHARED_MANIFEST),
        ] {
            fixture.write(
                &format!("{module}/build-profile.json5"),
                MODULE_BUILD_PROFILE,
            );
            fixture.write(&format!("{module}/src/main/module.json5"), manifest);
            fixture.write(
                &format!("{module}/src/main/ets/index.ets"),
                "export const module = 1;\n",
            );
        }
        fixture.write("entry/oh-package.json5", ENTRY_PACKAGE);
        fixture.write("library/oh-package.json5", LIBRARY_PACKAGE);
        // The `shared` module deliberately has no `oh-package.json5`: it still
        // appears in `modules` but contributes no package or version.
        fixture.write("shared/src/default/ets/index.ets", "export const x = 1;\n");
        fs::create_dir_all(project.join("entry/src/main/ets/pages")).unwrap();
        fs::write(
            project.join("entry/src/main/ets/pages/Index.ets"),
            "@Entry\n@Component\nstruct Index {\n  build() {\n  }\n}\n",
        )
        .unwrap();
        fixture
    }

    /// A project directory with a `build-profile.json5` only.
    fn bare(profile: &str) -> Self {
        let fixture = Self {
            root: tempfile::tempdir().unwrap(),
        };
        fixture.install_recorders();
        fs::create_dir_all(fixture.project()).unwrap();
        fixture.write("build-profile.json5", profile);
        fixture
    }

    fn install_recorders(&self) {
        let bin = self.bin();
        fs::create_dir_all(&bin).unwrap();
        let calls = self.calls();
        for name in RECORDED_COMMANDS {
            let path = bin.join(name);
            fs::write(
                &path,
                format!(
                    "#!/bin/sh\nprintf '%s %s\\n' '{name}' \"$*\" >> '{}'\nexit 0\n",
                    calls.display()
                ),
            )
            .unwrap();
            let mut permissions = fs::metadata(&path).unwrap().permissions();
            use std::os::unix::fs::PermissionsExt;
            permissions.set_mode(0o755);
            fs::set_permissions(&path, permissions).unwrap();
        }
    }

    fn root(&self) -> PathBuf {
        self.root.path().to_path_buf()
    }

    fn project(&self) -> PathBuf {
        self.root.path().join("project")
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    fn bin(&self) -> PathBuf {
        self.root.path().join("bin")
    }

    fn calls(&self) -> PathBuf {
        self.root.path().join("calls.log")
    }

    fn write(&self, relative: &str, contents: &str) {
        let path = self.project().join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    /// Run from the project root.
    fn run(&self, args: &[&str]) -> Output {
        self.run_in(&self.project(), args)
    }

    fn run_in(&self, directory: &Path, args: &[&str]) -> Output {
        coverage_process::hapx()
            .args(args)
            .current_dir(directory)
            .env("HAPX_HOME", self.home())
            .env("PATH", self.bin())
            .env_remove("HAPX_CONFIG_DIR")
            .env_remove("HAPX_DATA_DIR")
            .env_remove("HAPX_CACHE_DIR")
            .env_remove("HAPX_STATE_DIR")
            .env_remove("HAPX_RUNTIME_DIR")
            .env_remove("HAPX_TOOLCHAIN")
            .output()
            .expect("hapx should start")
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("hapx stdout is UTF-8")
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("hapx stderr is UTF-8")
}

fn document(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is not one JSON document ({error}): {}\nstderr: {}",
            stdout(output),
            stderr(output)
        )
    })
}

fn path(root: &Path, relative: &str) -> String {
    root.join(relative).display().to_string()
}

fn package_id(root: &Path, relative: &str) -> String {
    format!("path+file://{}", path(root, relative))
}

/// The complete expected document for [`Fixture::new`] at `root`.
///
/// `root` is the canonical project path, because discovery canonicalizes it.
fn expected_document(root: &Path) -> Value {
    let root = root.canonicalize().unwrap();
    let id = |relative: &str| package_id(&root, relative);
    json!({
        "workspace_root": root.display().to_string(),
        "manifest_path": path(&root, "build-profile.json5"),
        "selected_modules": [
            { "name": "entry", "target": null },
            { "name": "library", "target": null },
            { "name": "shared", "target": null },
        ],
        "application": {
            "bundle_name": "com.example.metadata",
            "version_name": "2.3.4",
            "version_code": 42,
        },
        "products": [
            {
                "name": "default",
                "modules": ["entry", "library", "shared"],
                "sdk": {
                    "compile": "6.0.0(20)",
                    "compatible": "5.0.0(12)",
                    "target": "6.0.0(20)",
                },
            },
            {
                "name": "tablet",
                "modules": ["shared"],
                "sdk": { "compile": null, "compatible": null, "target": "6.0.1(21)" },
            },
        ],
        "modules": [
            {
                "name": "entry",
                "root": path(&root, "entry"),
                "build_profile_path": path(&root, "entry/build-profile.json5"),
                "manifest_path": path(&root, "entry/src/main/module.json5"),
                "kind": "entry",
                "source_roots": [path(&root, "entry/src/main")],
                "targets": [
                    { "name": "default", "apply_to_products": null },
                    { "name": "ohosTest", "apply_to_products": null },
                ],
            },
            {
                "name": "library",
                "root": path(&root, "library"),
                "build_profile_path": path(&root, "library/build-profile.json5"),
                "manifest_path": path(&root, "library/src/main/module.json5"),
                "kind": "har",
                "source_roots": [path(&root, "library/src/main")],
                "targets": [{ "name": "default", "apply_to_products": ["default"] }],
            },
            {
                "name": "shared",
                "root": path(&root, "shared"),
                "build_profile_path": path(&root, "shared/build-profile.json5"),
                "manifest_path": path(&root, "shared/src/main/module.json5"),
                "kind": "shared",
                "source_roots": [
                    path(&root, "shared/src/default"),
                    path(&root, "shared/src/main"),
                ],
                "targets": [{ "name": "default", "apply_to_products": ["default", "tablet"] }],
            },
        ],
        "packages": [
            {
                "id": id("entry/oh-package.json5"),
                "name": "entry",
                "version": "1.0.0",
                "manifest_path": path(&root, "entry/oh-package.json5"),
                "source": "module",
                "dependencies": [
                    {
                        "name": "@ohos/hypium",
                        "alias": null,
                        "constraint": "1.0.19",
                        "kind": "dev",
                        "manifest_path": path(&root, "entry/oh-package.json5"),
                    },
                    {
                        "name": "@scope/utils",
                        "alias": "@scope/real-utils",
                        "constraint": "npm:@scope/real-utils@^2.0.0",
                        "kind": "normal",
                        "manifest_path": path(&root, "entry/oh-package.json5"),
                    },
                    {
                        "name": "library",
                        "alias": null,
                        "constraint": "file:../library",
                        "kind": "normal",
                        "manifest_path": path(&root, "entry/oh-package.json5"),
                    },
                ],
            },
            {
                "id": id("library/oh-package.json5"),
                "name": "library",
                "version": null,
                "manifest_path": path(&root, "library/oh-package.json5"),
                "source": "module",
                "dependencies": [],
            },
            {
                "id": id("oh-package.json5"),
                "name": "metadata-app",
                "version": "1.0.0",
                "manifest_path": path(&root, "oh-package.json5"),
                "source": "root",
                "dependencies": [
                    {
                        "name": "@ohos/hypium",
                        "alias": null,
                        "constraint": "1.0.19",
                        "kind": "dev",
                        "manifest_path": path(&root, "oh-package.json5"),
                    },
                    {
                        "name": "dayjs",
                        "alias": null,
                        "constraint": "^1.11.11",
                        "kind": "normal",
                        "manifest_path": path(&root, "oh-package.json5"),
                    },
                ],
            },
        ],
        "workspace_members": [
            id("entry/oh-package.json5"),
            id("library/oh-package.json5"),
            id("oh-package.json5"),
        ],
        "resolve": null,
        "diagnostics": [],
    })
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "exit {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        stdout(output),
        stderr(output)
    );
}

fn assert_usage_failure(fixture: &Fixture, args: &[&str], needle: &str) {
    let output = fixture.run(args);
    assert_eq!(
        output.status.code(),
        Some(2),
        "expected a usage/config failure for {args:?}; stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
    assert!(
        output.stdout.is_empty(),
        "a failure must not write partial stdout: {}",
        stdout(&output)
    );
    assert!(
        stderr(&output).contains(needle),
        "stderr should contain {needle:?}: {}",
        stderr(&output)
    );
}

/// Recursive `(relative path, byte length)` snapshot; content is covered by
/// the length plus the fixture being immutable, and atime changes are ignored.
fn tree(root: &Path) -> Vec<(PathBuf, u64)> {
    let mut entries = Vec::new();
    fn walk(root: &Path, directory: &Path, entries: &mut Vec<(PathBuf, u64)>) {
        let mut children = fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        children.sort();
        for child in children {
            if child.is_dir() {
                walk(root, &child, entries);
            } else {
                entries.push((
                    child.strip_prefix(root).unwrap().to_path_buf(),
                    fs::metadata(&child).unwrap().len(),
                ));
            }
        }
    }
    walk(root, root, &mut entries);
    entries
}

#[test]
fn the_complete_document_is_a_stable_snapshot() {
    let fixture = Fixture::new();
    let output = fixture.run(&["metadata", "--no-deps"]);
    assert_success(&output);
    assert!(stderr(&output).is_empty(), "stderr: {}", stderr(&output));

    let document = document(&output);
    assert_eq!(document, expected_document(&fixture.project()));

    // The default is one compact JSON line.
    let text = stdout(&output);
    assert!(text.ends_with('\n'), "output ends with a newline");
    assert_eq!(text.trim_end().lines().count(), 1, "compact output");

    // No signing material, password, certificate or raw config leaks.
    for secret in [
        "sample-secret",
        "sample-secret",
        "secret.cer",
        "signingConfigs",
    ] {
        assert!(
            !text.contains(secret),
            "stdout leaked signing material {secret:?}"
        );
    }
}

#[test]
fn pretty_and_the_json_alias_render_the_same_document() {
    let fixture = Fixture::new();
    let compact = fixture.run(&["metadata", "--no-deps"]);
    assert_success(&compact);

    let pretty = fixture.run(&["metadata", "--no-deps", "--pretty"]);
    assert_success(&pretty);
    assert_eq!(document(&pretty), document(&compact));
    let pretty_text = stdout(&pretty);
    assert!(pretty_text.contains("\n  \""), "pretty output is indented");
    assert!(pretty_text.lines().count() > 1);

    let alias = fixture.run(&["metadata", "--no-deps", "--json"]);
    assert_success(&alias);
    assert_eq!(alias.stdout, compact.stdout, "--json is the default alias");

    let alias_pretty = fixture.run(&["metadata", "--no-deps", "--json", "--pretty"]);
    assert_success(&alias_pretty);
    assert_eq!(alias_pretty.stdout, pretty.stdout);

    let no_deps = fixture.run(&["metadata", "--no-deps"]);
    assert_success(&no_deps);
    assert_eq!(
        no_deps.stdout, compact.stdout,
        "phase 1 --no-deps is the default document"
    );
}

#[test]
fn jq_filters_the_complete_document() {
    let fixture = Fixture::new();

    let names = fixture.run(&["metadata", "--no-deps", "--jq", ".modules[].name"]);
    assert_success(&names);
    assert_eq!(stdout(&names), "entry\nlibrary\nshared\n");

    let count = fixture.run(&["metadata", "--no-deps", "--jq", ".packages | length"]);
    assert_success(&count);
    assert_eq!(stdout(&count), "3\n");

    let projection = fixture.run(&[
        "metadata",
        "--no-deps",
        "--jq",
        "{root: .workspace_root, resolve: .resolve, members: (.workspace_members | length)}",
    ]);
    assert_success(&projection);
    let projected = document(&projection);
    assert_eq!(
        projected,
        json!({
            "root": fixture.project().canonicalize().unwrap().display().to_string(),
            "resolve": null,
            "members": 3,
        })
    );

    // `--jq` wins over `--pretty` and still applies to the complete document.
    let pretty_filtered = fixture.run(&[
        "metadata",
        "--no-deps",
        "--pretty",
        "--jq",
        ".modules[].kind",
    ]);
    assert_success(&pretty_filtered);
    assert_eq!(stdout(&pretty_filtered), "entry\nhar\nshared\n");

    // A jq null result prints one empty line, like the repository's other
    // structured commands.
    let target = fixture.run(&[
        "metadata",
        "--no-deps",
        "--jq",
        ".selected_modules[0].target",
    ]);
    assert_success(&target);
    assert_eq!(stdout(&target), "\n");
}

#[test]
fn dash_c_selects_the_whole_project_or_one_module() {
    let fixture = Fixture::new();
    let project = fixture.project();

    let root = fixture.run(&["-C", project.to_str().unwrap(), "metadata", "--no-deps"]);
    assert_success(&root);
    assert_eq!(document(&root), expected_document(&project));

    // The module directory and a directory inside it both infer that module.
    for directory in [
        project.join("entry"),
        project.join("entry/src/main/ets/pages"),
    ] {
        let output = fixture.run_in(&directory, &["metadata", "--no-deps"]);
        assert_success(&output);
        let document = document(&output);
        assert_eq!(
            document["selected_modules"],
            json!([{ "name": "entry", "target": null }])
        );
        assert_eq!(
            document["modules"]
                .as_array()
                .unwrap()
                .iter()
                .map(|module| module["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["entry"]
        );
        // Project context survives: application, all products and the root
        // package remain, and product module references are projected.
        assert_eq!(
            document["application"]["bundle_name"],
            json!("com.example.metadata")
        );
        assert_eq!(
            document["products"]
                .as_array()
                .unwrap()
                .iter()
                .map(|product| {
                    (
                        product["name"].as_str().unwrap().to_owned(),
                        product["modules"].clone(),
                    )
                })
                .collect::<Vec<_>>(),
            [
                ("default".to_owned(), json!(["entry"])),
                ("tablet".to_owned(), json!([])),
            ]
        );
        assert_eq!(
            document["packages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|package| package["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["entry", "metadata-app"]
        );
        assert_eq!(document["workspace_members"].as_array().unwrap().len(), 2);
    }

    // A relative `-C` resolves against the current directory.
    let relative = fixture.run_in(&fixture.root(), &["-C", "project", "metadata", "--no-deps"]);
    assert_success(&relative);
    assert_eq!(document(&relative), expected_document(&project));
}

#[test]
fn explicit_selection_overrides_inference_and_is_checked() {
    let fixture = Fixture::new();
    let project = fixture.project();

    let explicit = fixture.run_in(
        &project.join("entry"),
        &["metadata", "--no-deps", "--modules", "library,shared"],
    );
    assert_success(&explicit);
    let explicit_document = document(&explicit);
    assert_eq!(
        explicit_document["selected_modules"],
        json!([
            { "name": "library", "target": null },
            { "name": "shared", "target": null },
        ])
    );
    assert_eq!(
        explicit_document["modules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|module| module["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["library", "shared"]
    );

    // Comma-separated, repeated and target-qualified forms de-duplicate.
    let repeated = fixture.run(&[
        "metadata",
        "--no-deps",
        "--modules",
        "entry@default",
        "--modules",
        "entry@default,entry@default",
    ]);
    assert_success(&repeated);
    let repeated_document = document(&repeated);
    assert_eq!(
        repeated_document["selected_modules"],
        json!([{ "name": "entry", "target": "default" }])
    );
    assert_eq!(
        repeated_document["modules"][0]["targets"],
        json!([{ "name": "default", "apply_to_products": null }]),
        "an explicit target only projects that target"
    );

    // A target-less occurrence of the same module dominates a qualified one:
    // it describes every target, so the selection stays target-less.
    let dominated = fixture.run(&[
        "metadata",
        "--no-deps",
        "--modules",
        "entry@default",
        "--modules",
        "entry,entry",
    ]);
    assert_success(&dominated);
    assert_eq!(
        document(&dominated)["selected_modules"],
        json!([{ "name": "entry", "target": null }])
    );

    // Selecting the module without a target restores every target.
    let all_targets = fixture.run(&["metadata", "--no-deps", "--modules", "entry"]);
    assert_success(&all_targets);
    assert_eq!(
        document(&all_targets)["modules"][0]["targets"],
        json!([
            { "name": "default", "apply_to_products": null },
            { "name": "ohosTest", "apply_to_products": null },
        ])
    );

    assert_usage_failure(
        &fixture,
        &["metadata", "--no-deps", "--modules", "missing"],
        "module 'missing' was not found",
    );
    assert_usage_failure(
        &fixture,
        &["metadata", "--no-deps", "--modules", "entry@phone"],
        "target 'phone' was not found in module 'entry'",
    );
    assert_usage_failure(
        &fixture,
        &["metadata", "--no-deps", "--modules", "entry,"],
        "empty module selection item",
    );
    assert_usage_failure(
        &fixture,
        &["metadata", "--no-deps", "--modules", "entry@"],
        "empty target",
    );
}

#[test]
fn quiet_verbose_and_color_change_no_result_bytes() {
    let fixture = Fixture::new();
    let baseline = fixture.run(&["metadata", "--no-deps"]);
    assert_success(&baseline);

    for args in [
        vec!["-q", "metadata", "--no-deps"],
        vec!["--quiet", "metadata", "--no-deps"],
        vec!["--color", "never", "metadata", "--no-deps"],
        vec!["--color", "always", "metadata", "--no-deps"],
        vec!["--verbose", "metadata", "--no-deps"],
        vec![
            "-q",
            "--verbose",
            "--color",
            "never",
            "metadata",
            "--no-deps",
        ],
    ] {
        let output = fixture.run(&args);
        assert_success(&output);
        assert_eq!(
            output.stdout,
            baseline.stdout,
            "stdout changed for {args:?}: {}",
            stderr(&output)
        );
    }

    // Verbose logging is stderr-only.
    let verbose = fixture.run(&["--verbose", "metadata", "--no-deps"]);
    assert_success(&verbose);
    assert!(
        stderr(&verbose).contains("workspace root"),
        "stderr: {}",
        stderr(&verbose)
    );
    assert!(
        stderr(&verbose).contains("Detail"),
        "verbose detail reaches stderr: {}",
        stderr(&verbose)
    );
}

#[test]
fn repeated_execution_is_byte_identical() {
    let fixture = Fixture::new();
    let first = fixture.run(&["metadata", "--no-deps"]);
    let second = fixture.run(&["metadata", "--no-deps"]);
    assert_success(&first);
    assert_success(&second);
    assert_eq!(first.stdout, second.stdout);

    let first_pretty = fixture.run(&["metadata", "--no-deps", "--pretty"]);
    let second_pretty = fixture.run(&["metadata", "--no-deps", "--pretty"]);
    assert_success(&first_pretty);
    assert_success(&second_pretty);
    assert_eq!(first_pretty.stdout, second_pretty.stdout);
}

#[test]
fn an_empty_module_and_missing_optional_files_project_to_nulls() {
    let fixture = Fixture::bare("{ modules: [{ name: 'empty', srcPath: './empty' }] }");
    let output = fixture.run(&["metadata", "--no-deps"]);
    assert_success(&output);
    let document = document(&output);
    let project = fixture.project().canonicalize().unwrap();

    assert_eq!(document["application"], Value::Null);
    assert_eq!(document["modules"].as_array().unwrap().len(), 1);
    assert_eq!(document["modules"][0]["name"], json!("empty"));
    assert_eq!(document["modules"][0]["build_profile_path"], Value::Null);
    assert_eq!(document["modules"][0]["manifest_path"], Value::Null);
    assert_eq!(document["modules"][0]["kind"], Value::Null);
    assert_eq!(document["modules"][0]["source_roots"], json!([]));
    assert_eq!(document["modules"][0]["targets"], json!([]));
    assert_eq!(document["packages"], json!([]));
    assert_eq!(document["workspace_members"], json!([]));
    assert_eq!(document["products"], json!([]));
    assert_eq!(document["resolve"], Value::Null);
    assert_eq!(
        document["diagnostics"],
        json!([
            {
                "severity": "warning",
                "message": "AppScope/app.json5 was not found; application fields are null",
                "path": path(&project, "AppScope/app.json5"),
            },
            {
                "severity": "warning",
                "message": "module build profile was not found; build_profile_path is null",
                "path": path(&project, "empty/build-profile.json5"),
            },
            {
                "severity": "warning",
                "message": "module manifest was not found; kind is null",
                "path": path(&project, "empty/src/main/module.json5"),
            },
        ])
    );
}

#[test]
fn an_empty_project_may_select_nothing() {
    let fixture = Fixture::bare("{ modules: [] }");
    let output = fixture.run(&["metadata", "--no-deps"]);
    assert_success(&output);
    let document = document(&output);
    assert_eq!(document["selected_modules"], json!([]));
    assert_eq!(document["modules"], json!([]));
    assert_eq!(document["workspace_members"], json!([]));
    assert_usage_failure(
        &fixture,
        &["metadata", "--no-deps", "--modules", "entry"],
        "not found",
    );
}

#[test]
fn a_dev_eco_style_root_package_reports_a_null_name() {
    let fixture = Fixture::new();
    // DevEco's generated project-root manifest declares no name.
    fixture.write(
        "oh-package.json5",
        r#"{
            modelVersion: '26.0.0',
            description: 'Please describe the basic information.',
            devDependencies: { '@ohos/hypium': '1.0.25' },
        }"#,
    );
    let output = fixture.run(&["metadata", "--no-deps"]);
    assert_success(&output);
    let document = document(&output);
    let root = document["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|package| package["source"] == json!("root"))
        .expect("the root package is present");
    assert_eq!(root["name"], Value::Null, "no name is invented");
    assert_eq!(root["version"], Value::Null);
    assert_eq!(root["dependencies"][0]["name"], json!("@ohos/hypium"));
    assert!(
        document["workspace_members"]
            .as_array()
            .unwrap()
            .contains(&json!(package_id(
                &fixture.project().canonicalize().unwrap(),
                "oh-package.json5"
            )))
    );
}

#[test]
fn unicode_and_space_paths_are_reported_verbatim() {
    let fixture = Fixture::new();
    let renamed = fixture.root().join("project with 空格");
    fs::rename(fixture.project(), &renamed).unwrap();

    let output = fixture.run_in(&renamed, &["metadata", "--no-deps"]);
    assert_success(&output);
    let document = document(&output);
    let canonical = renamed.canonicalize().unwrap();
    assert_eq!(
        document["workspace_root"],
        json!(canonical.display().to_string())
    );
    assert_eq!(
        document["modules"][0]["root"],
        json!(canonical.join("entry").display().to_string())
    );
    assert_eq!(
        document["modules"][0]["manifest_path"],
        json!(
            canonical
                .join("entry/src/main/module.json5")
                .display()
                .to_string()
        )
    );
}

#[test]
fn a_symlinked_project_is_projected_through_its_canonical_root() {
    let fixture = Fixture::new();
    let link = fixture.root().join("project-link");
    std::os::unix::fs::symlink(fixture.project(), &link).unwrap();

    let output = fixture.run_in(&link, &["metadata", "--no-deps"]);
    assert_success(&output);
    let document = document(&output);
    let canonical = fixture.project().canonicalize().unwrap();
    assert_eq!(
        document["workspace_root"],
        json!(canonical.display().to_string())
    );
    assert_eq!(
        document["modules"][0]["root"],
        json!(canonical.join("entry").display().to_string())
    );
}

#[test]
fn nested_discovery_stops_at_the_project_root_not_a_module_profile() {
    let fixture = Fixture::new();
    // A module-level `build-profile.json5` must not be mistaken for the
    // project root when walking upward from a source directory: the reported
    // workspace is the project, while the effective selection is the module
    // the directory belongs to.
    let nested = fixture.project().join("entry/src/main/ets");
    let output = fixture.run_in(&nested, &["metadata", "--no-deps"]);
    assert_success(&output);
    let document = document(&output);
    assert_eq!(
        document["workspace_root"],
        json!(
            fixture
                .project()
                .canonicalize()
                .unwrap()
                .display()
                .to_string()
        )
    );
    assert_eq!(
        document["manifest_path"],
        json!(
            fixture
                .project()
                .canonicalize()
                .unwrap()
                .join("build-profile.json5")
                .display()
                .to_string()
        )
    );
    assert_eq!(
        document["selected_modules"],
        json!([{ "name": "entry", "target": null }])
    );
}

#[test]
fn an_unknown_module_kind_is_reported_as_declared() {
    let fixture = Fixture::new();
    fixture.write(
        "library/src/main/module.json5",
        r#"{ module: { name: "library", type: "quantum" } }"#,
    );
    let output = fixture.run(&["metadata", "--no-deps"]);
    assert_success(&output);
    let document = document(&output);
    let library = document["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|module| module["name"] == json!("library"))
        .unwrap();
    assert_eq!(library["kind"], json!("quantum"));
}

#[test]
fn invalid_projects_are_usage_errors_with_empty_stdout() {
    // Corrupt JSON5 in the required project profile.
    let fixture = Fixture::new();
    fixture.write("build-profile.json5", "{ modules: [");
    assert_usage_failure(&fixture, &["metadata", "--no-deps"], "invalid JSON5");

    // A wrong type is a configuration error, not a fallback.
    let fixture = Fixture::new();
    fixture.write(
        "AppScope/app.json5",
        "{ app: { bundleName: 'com.example.metadata', versionCode: 'forty-two' } }",
    );
    assert_usage_failure(&fixture, &["metadata", "--no-deps"], "invalid JSON5");

    // Duplicate module names.
    let fixture = Fixture::new();
    fixture.write(
        "build-profile.json5",
        "{ modules: [{ name: 'entry', srcPath: './entry' }, { name: 'entry', srcPath: './library' }] }",
    );
    assert_usage_failure(
        &fixture,
        &["metadata", "--no-deps"],
        "duplicate module name",
    );

    // A `srcPath` that leaves the workspace.
    let fixture = Fixture::new();
    fixture.write(
        "build-profile.json5",
        "{ modules: [{ name: 'entry', srcPath: '../outside' }] }",
    );
    assert_usage_failure(
        &fixture,
        &["metadata", "--no-deps"],
        "srcPath that escapes the workspace root",
    );

    // An existing-but-unreadable manifest (a directory where a file belongs).
    let fixture = Fixture::new();
    fs::remove_file(fixture.project().join("library/oh-package.json5")).unwrap();
    fs::create_dir(fixture.project().join("library/oh-package.json5")).unwrap();
    assert_usage_failure(&fixture, &["metadata", "--no-deps"], "failed to read");

    // A corrupt optional module manifest is an error, not a null kind.
    let fixture = Fixture::new();
    fixture.write("library/src/main/module.json5", "{ module: {");
    assert_usage_failure(&fixture, &["metadata", "--no-deps"], "invalid JSON5");

    // A directory that is not a project.
    let fixture = Fixture::bare("{}");
    assert_usage_failure(
        &fixture,
        &["metadata", "--no-deps"],
        "not in a valid HarmonyOS project",
    );

    // A directory that does not exist.
    let fixture = Fixture::new();
    assert_usage_failure(
        &fixture,
        &[
            "-C",
            "/nonexistent/metadata-project",
            "metadata",
            "--no-deps",
        ],
        "--directory must point to an existing directory",
    );

    // The command rejects a manifest-path input and an output-format version.
    let fixture = Fixture::new();
    assert_usage_failure(
        &fixture,
        &[
            "metadata",
            "--no-deps",
            "--manifest-path",
            "build-profile.json5",
        ],
        "unexpected argument",
    );
    assert_usage_failure(
        &fixture,
        &["metadata", "--no-deps", "--format-version", "1"],
        "unexpected argument",
    );
}

#[test]
fn bad_jq_is_a_usage_error_and_a_runtime_failure_has_no_partial_stdout() {
    let fixture = Fixture::new();
    assert_usage_failure(
        &fixture,
        &["metadata", "--no-deps", "--jq", ".modules =="],
        "invalid --jq expression",
    );

    let runtime = fixture.run(&[
        "metadata",
        "--no-deps",
        "--jq",
        ".modules[] | error(\"stop\")",
    ]);
    assert_eq!(runtime.status.code(), Some(1), "runtime output failure");
    assert!(
        runtime.stdout.is_empty(),
        "buffered jq failure must leave stdout empty: {}",
        stdout(&runtime)
    );
    assert!(
        stderr(&runtime).contains("--jq evaluation failed"),
        "stderr: {}",
        stderr(&runtime)
    );
}

#[test]
fn the_command_has_no_external_calls_and_writes_nothing() {
    let fixture = Fixture::new();
    let before = tree(&fixture.project());
    let home = fixture.home();

    let output = fixture.run(&["metadata", "--no-deps", "--pretty"]);
    assert_success(&output);

    assert_eq!(before, tree(&fixture.project()), "project tree changed");
    assert!(
        !fixture.calls().exists(),
        "an external command was executed: {:?}",
        fs::read_to_string(fixture.calls()).ok()
    );
    assert!(
        !home.exists(),
        "metadata wrote to the hapx home: {}",
        home.display()
    );
}

// ---------------------------------------------------------------------------
// Offline dependency graph
// ---------------------------------------------------------------------------

/// A project that exercises the graph: a root lock, a module lock in each
/// supported dialect, an alias install, a nested multi-version install, an
/// unselected-but-reachable module and a module without a package.
impl Fixture {
    fn graph() -> Self {
        let fixture = Fixture::new();
        fixture.write(
            "build-profile.json5",
            r#"{
                modules: [
                    { name: "entry", srcPath: "./entry", targets: [{ name: "default" }] },
                    { name: "library", srcPath: "./library", targets: [{ name: "default" }] },
                    { name: "shared", srcPath: "./shared", targets: [{ name: "default" }] },
                    { name: "extra", srcPath: "./extra", targets: [{ name: "default" }] },
                ],
            }"#,
        );
        fixture.write(
            "oh-package.json5",
            r#"{ name: "metadata-app", version: "1.0.0", dependencies: { dayjs: "^1.11.11" } }"#,
        );
        // The real DevEco 26 project-lock shape: flat `name@version` keys with
        // per-entry name/version, plus the `meta`/`specifiers` fields the graph
        // ignores. No synthetic `oh_modules/<name>` key is needed.
        fixture.write(
            "oh-package-lock.json5",
            r#"{
                meta: { stableOrder: true, enableUnifiedLockfile: false },
                lockfileVersion: 3,
                specifiers: { "dayjs@^1.11.11": "dayjs@1.11.13" },
                packages: {
                    "dayjs@1.11.13": {
                        name: "dayjs",
                        version: "1.11.13",
                        resolved: "https://ohpm.openharmony.cn/ohpm/dayjs/-/dayjs-1.11.13.tgz",
                        integrity: "sha512-AbCg==",
                        registryType: "ohpm",
                    },
                },
            }"#,
        );
        fixture.installed("", "dayjs", r#"{ name: "dayjs", version: "1.11.13" }"#);

        fixture.write(
            "entry/oh-package.json5",
            r#"{
                name: "entry",
                version: "1.0.0",
                dependencies: {
                    dayjs: "^1.11.11",
                    library: "file:../library",
                    utils: "npm:@scope/real-utils@^2.0.0",
                },
                devDependencies: { "@ohos/hypium": "1.0.25" },
            }"#,
        );
        // The module-level dependency (`module.json5` form) reaches `shared`,
        // which has no oh-package.json5.
        fixture.write(
            "entry/src/main/module.json5",
            r#"{ module: { name: "entry", type: "entry", dependencies: [{ moduleName: "shared" }] } }"#,
        );
        fixture.write(
            "entry/oh-package-lock.json5",
            r#"{
                lockfileVersion: 3,
                packages: {
                    "dayjs@1.11.13": { name: "dayjs", version: "1.11.13" },
                    "utils@2.0.1": { name: "@scope/real-utils", version: "2.0.1" },
                    "@ohos/hypium@1.0.25": { name: "@ohos/hypium", version: "1.0.25" },
                },
            }"#,
        );
        fixture.installed("entry", "dayjs", r#"{ name: "dayjs", version: "1.11.13" }"#);
        // An installed package's devDependencies are declarations, not part of
        // the consumer's install; ohpm does not install them.
        fixture.installed(
            "entry",
            "utils",
            r#"{ name: "@scope/real-utils", version: "2.0.1", dependencies: { transitive: "^1" }, devDependencies: { "dev-tool": "^1" } }"#,
        );
        // The nested copy wins over the entry-scope copy of the same name.
        fixture.installed(
            "entry/oh_modules/utils",
            "transitive",
            r#"{ name: "transitive", version: "1.0.0" }"#,
        );
        fixture.installed(
            "entry",
            "transitive",
            r#"{ name: "transitive", version: "0.9.0" }"#,
        );
        fixture.installed(
            "entry",
            "@ohos/hypium",
            r#"{ name: "@ohos/hypium", version: "1.0.25" }"#,
        );

        fixture.write(
            "library/oh-package.json5",
            r#"{ name: "library", dependencies: { dayjs: "^2.0.0" } }"#,
        );
        // The real DevEco 26 store-lock shape: `lockVersion: "1.0"`, a
        // `modules` map the graph ignores, and `packages` keyed by
        // `name@version`.
        fixture.store_lock(
            "library",
            r#"{
                lockVersion: "1.0",
                settings: { resolveConflict: true, installAll: true },
                modules: { ".": { dependencies: { dayjs: "^2.0.0" }, devDependencies: {} } },
                packages: {
                    "dayjs@2.0.0": {
                        integrity: "sha512-AbCg==",
                        storePath: "oh_modules/.ohpm/dayjs@2.0.0",
                        dependencies: {},
                    },
                },
            }"#,
        );
        fixture.installed("library", "dayjs", r#"{ name: "dayjs", version: "2.0.0" }"#);

        // HAR and HSP module kinds: the graph treats them as project modules
        // and still proves their declared edges.
        fixture.write(
            "library/src/main/module.json5",
            r#"{ module: { name: "library", type: "har" } }"#,
        );
        fixture.write(
            "shared/src/main/module.json5",
            r#"{ module: { name: "shared", type: "shared" } }"#,
        );

        // A module the selection does not name but `entry` depends on.
        fixture.write("extra/oh-package.json5", r#"{ name: "extra" }"#);
        fixture.write(
            "extra/src/main/module.json5",
            r#"{ module: { name: "extra", type: "har" } }"#,
        );
        fixture
    }

    fn installed(&self, scope: &str, directory: &str, manifest: &str) {
        let relative = if scope.is_empty() {
            format!("oh_modules/{directory}/oh-package.json5")
        } else {
            format!("{scope}/oh_modules/{directory}/oh-package.json5")
        };
        self.write(&relative, manifest);
    }

    fn store_lock(&self, scope: &str, text: &str) {
        let relative = if scope.is_empty() {
            "oh_modules/.ohpm/lock.json5".to_owned()
        } else {
            format!("{scope}/oh_modules/.ohpm/lock.json5")
        };
        self.write(&relative, text);
    }

    fn install_root(&self) -> PathBuf {
        self.project().canonicalize().unwrap()
    }

    fn remove_project_path(&self, relative: &str) {
        let path = self.project().join(relative);
        if path.is_dir() {
            fs::remove_dir_all(path).unwrap();
        } else if path.exists() {
            fs::remove_file(path).unwrap();
        }
    }
}

fn package_ids(document: &Value) -> BTreeSet<&str> {
    document["packages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|package| package["id"].as_str().unwrap())
        .collect()
}

fn edge<'a>(document: &'a Value, node_name: &str, dependency: &str) -> &'a Value {
    document["resolve"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["name"] == json!(node_name))
        .unwrap_or_else(|| panic!("node {node_name} is missing"))
        .get("deps")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .find(|edge| edge["name"] == json!(dependency))
        .unwrap_or_else(|| panic!("edge {dependency} is missing on {node_name}"))
}

#[test]
fn the_default_run_projects_a_complete_referenceable_graph() {
    let fixture = Fixture::graph();
    let before = tree(&fixture.project());
    let output = fixture.run(&["metadata"]);
    assert_success(&output);
    assert_eq!(
        before,
        tree(&fixture.project()),
        "the graph wrote to the project"
    );
    assert!(
        !fixture.calls().exists(),
        "the graph executed an external command: {:?}",
        fs::read_to_string(fixture.calls()).ok()
    );
    assert!(!fixture.home().exists(), "the graph wrote to the hapx home");
    let document = document(&output);
    let resolve = &document["resolve"];
    assert_eq!(document["selected_modules"].as_array().unwrap().len(), 4);
    assert_eq!(resolve["complete"], json!(true), "{resolve}");
    assert_eq!(resolve["issues"], json!([]));

    // Every edge target closes over packages[].id, and every node ID is unique.
    let ids = package_ids(&document);
    let nodes = resolve["nodes"].as_array().unwrap();
    let node_ids: BTreeSet<&str> = nodes
        .iter()
        .map(|node| node["id"].as_str().unwrap())
        .collect();
    assert_eq!(node_ids.len(), nodes.len(), "node IDs are unique");
    for node in nodes {
        for edge in node["deps"].as_array().unwrap() {
            if let Some(pkg) = edge["pkg"].as_str() {
                assert!(ids.contains(pkg), "edge pkg {pkg} is not in packages");
                assert!(node_ids.contains(pkg), "edge pkg {pkg} has no node");
            }
            assert_eq!(edge["status"], json!("resolved"), "{edge}");
        }
    }

    // Full-project roots include the root package and every module package,
    // including the module without a package.
    let roots: BTreeSet<&str> = resolve["roots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|root| root.as_str().unwrap())
        .collect();
    let root = fixture.install_root();
    for expected in [
        id_of(&root, "oh-package.json5"),
        id_of(&root, "entry/oh-package.json5"),
        id_of(&root, "library/oh-package.json5"),
        id_of(&root, "extra/oh-package.json5"),
        "module://shared".to_owned(),
    ] {
        assert!(roots.contains(expected.as_str()), "missing root {expected}");
    }

    // Multi-version: two installed copies of dayjs are two nodes.
    let entry_dayjs = edge(&document, "entry", "dayjs")["pkg"].as_str().unwrap();
    let library_dayjs = edge(&document, "library", "dayjs")["pkg"].as_str().unwrap();
    assert_ne!(entry_dayjs, library_dayjs);
    assert!(entry_dayjs.contains("entry/oh_modules/dayjs/oh-package.json5"));
    assert!(library_dayjs.contains("library/oh_modules/dayjs/oh-package.json5"));

    // The dev list keeps its category and resolves through the same evidence.
    let dev = edge(&document, "entry", "@ohos/hypium");
    assert_eq!(dev["kind"], json!("dev"));
    assert_eq!(dev["source"]["field"], json!("devDependencies"));
    assert_eq!(dev["status"], json!("resolved"));

    // Alias: the manifest key is `utils`, the package identity is the target.
    let alias = edge(&document, "entry", "utils");
    assert_eq!(alias["alias"], json!("@scope/real-utils"));
    assert_eq!(alias["req"], json!("npm:@scope/real-utils@^2.0.0"));
    let alias_pkg = alias["pkg"].as_str().unwrap();
    assert!(alias_pkg.contains("entry/oh_modules/utils/oh-package.json5"));

    // The nested copy of `transitive` is chosen, not the hoisted one.
    let utils = document["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|package| package["id"] == json!(alias_pkg))
        .unwrap();
    assert_eq!(utils["name"], json!("@scope/real-utils"));
    let nested = edge(&document, "@scope/real-utils", "transitive")["pkg"]
        .as_str()
        .unwrap();
    assert!(nested.contains("entry/oh_modules/utils/oh_modules/transitive/"));
    // The installed package's dev list is retained in `packages[]` but is not
    // a traversed edge (ohpm never installs a dependency's devDependencies).
    assert!(
        utils["dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .any(|dependency| dependency["name"] == json!("dev-tool")
                && dependency["kind"] == json!("dev")),
        "the declaration stays in packages[]"
    );
    assert!(
        document["resolve"]["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["id"] == json!(alias_pkg))
            .unwrap()["deps"]
            .as_array()
            .unwrap()
            .iter()
            .all(|dependency| dependency["name"] != json!("dev-tool")),
        "an installed package's dev dependency is not an edge"
    );

    // The package-less module is a resolved module edge with no invented pkg.
    let shared = edge(&document, "entry", "shared");
    assert_eq!(shared["kind"], json!("module"));
    assert_eq!(shared["pkg"], Value::Null);
    assert_eq!(shared["status"], json!("resolved"));

    // Installed packages are not workspace members.
    let members: BTreeSet<&str> = document["workspace_members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|member| member.as_str().unwrap())
        .collect();
    assert!(!members.iter().any(|member| member.contains("oh_modules")));

    // Byte-identical repeated runs.
    let again = fixture.run(&["metadata"]);
    assert_success(&again);
    assert_eq!(output.stdout, again.stdout);
}

fn id_of(root: &Path, relative: &str) -> String {
    package_id(root, relative)
}

#[test]
fn a_module_selection_roots_only_the_selected_module_and_keeps_the_root_as_context() {
    let fixture = Fixture::graph();
    let output = fixture.run(&["metadata", "--modules", "entry"]);
    assert_success(&output);
    let selected_doc = document(&output);
    let resolve = &selected_doc["resolve"];
    assert_eq!(resolve["complete"], json!(true), "{resolve}");
    let root = fixture.install_root();
    assert_eq!(
        resolve["roots"],
        json!([id_of(&root, "entry/oh-package.json5")])
    );
    let node_ids: BTreeSet<&str> = resolve["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| node["id"].as_str().unwrap())
        .collect();
    assert!(
        !node_ids.contains(id_of(&root, "oh-package.json5").as_str()),
        "the root package is declaration context, not part of the selected closure"
    );
    assert!(
        selected_doc["packages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|package| package["source"] == json!("root")),
        "the root package stays in packages as context"
    );
    // `library` is reached through a file: dependency; `extra` is neither
    // selected nor reachable and contributes nothing.
    assert!(
        node_ids
            .iter()
            .any(|id| id.contains("library/oh-package.json5"))
    );
    assert!(
        !selected_doc["packages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|package| package["name"] == json!("extra"))
    );
    assert!(!node_ids.iter().any(|id| id.contains("extra")));

    // Naming every module explicitly is still a module selection: the root
    // package does not silently become a graph root just because the selection
    // happens to cover the whole project.
    let explicit_all = fixture.run(&["metadata", "--modules", "entry,library,shared,extra"]);
    assert_success(&explicit_all);
    let explicit_all_doc = document(&explicit_all);
    assert_eq!(explicit_all_doc["resolve"]["complete"], json!(true));
    let explicit_roots: BTreeSet<&str> = explicit_all_doc["resolve"]["roots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|root| root.as_str().unwrap())
        .collect();
    assert_eq!(explicit_roots.len(), 4);
    assert!(
        !explicit_roots.contains(id_of(&root, "oh-package.json5").as_str()),
        "an explicit --modules list is not the project-wide default: {explicit_roots:?}"
    );

    // A target-qualified selection keeps declaration edges and says so.
    let targeted = fixture.run(&["metadata", "--modules", "entry@default"]);
    assert_success(&targeted);
    let targeted_doc = document(&targeted);
    assert_eq!(
        targeted_doc["selected_modules"][0]["target"],
        json!("default")
    );
    assert_eq!(targeted_doc["resolve"]["complete"], json!(true));
    assert!(
        targeted_doc["resolve"]["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue["code"] == json!("target-filter-unverified"))
    );
}

#[test]
fn an_unselected_unreachable_module_is_never_scanned() {
    let fixture = Fixture::graph();
    // A corrupt package in a module the selection does not reach: a lazy scan
    // succeeds, an eager scan of every module would fail the whole command.
    fixture.write("extra/oh-package.json5", "{ name: 'extra',");
    let output = fixture.run(&["metadata", "--modules", "entry"]);
    assert_success(&output);
    assert_eq!(document(&output)["resolve"]["complete"], json!(true));

    // Selecting the whole project does read it, and reports the corruption.
    let all = fixture.run(&["metadata"]);
    assert_eq!(all.status.code(), Some(2), "{}", stderr(&all));
    assert!(all.stdout.is_empty());
    assert!(stderr(&all).contains("invalid JSON5"), "{}", stderr(&all));
}

#[test]
fn the_variant_install_root_is_not_a_package_root() {
    let fixture = Fixture::graph();
    // `oh_modules/default` is the discovered variant directory, not an install
    // root: the shared package-resolution rule never consults it, so a package
    // that only exists there does not prove a declared edge.
    fixture.write(
        "entry/oh-package.json5",
        r#"{
            name: "entry",
            version: "1.0.0",
            dependencies: { dayjs: "^1.11.11", legacy: "^1" },
        }"#,
    );
    fixture.write(
        "entry/oh_modules/default/legacy/oh-package.json5",
        r#"{ name: "legacy", version: "1.0.0" }"#,
    );
    let output = fixture.run(&["metadata", "--modules", "entry"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = document(&output);
    assert_eq!(
        edge(&document, "entry", "legacy")["status"],
        json!("missing"),
        "a package under oh_modules/default must not resolve the edge"
    );
    assert!(
        document["resolve"]["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|node| node["name"] != json!("legacy")),
        "the variant root contributed a node"
    );
}

#[test]
fn an_empty_project_has_a_complete_empty_graph() {
    let fixture = Fixture::bare("{ modules: [] }");
    let output = fixture.run(&["metadata"]);
    assert_success(&output);
    assert_eq!(
        document(&output)["resolve"],
        json!({ "complete": true, "issues": [], "nodes": [], "roots": [] })
    );
}

#[test]
fn no_deps_reads_no_lock_or_oh_modules_even_when_they_are_unreadable() {
    let fixture = Fixture::graph();
    let baseline = fixture.run(&["metadata", "--no-deps"]);
    assert_success(&baseline);

    // Corrupt lock JSON5 and turn an installed manifest into a directory: any
    // read of either input fails the default run and is harmless to --no-deps.
    fixture.write(
        "entry/oh-package-lock.json5",
        "{ lockfileVersion: 3, packages: {",
    );
    fixture.remove_project_path("entry/oh_modules/dayjs/oh-package.json5");
    fs::create_dir(
        fixture
            .project()
            .join("entry/oh_modules/dayjs/oh-package.json5"),
    )
    .unwrap();

    let fast = fixture.run(&["metadata", "--no-deps"]);
    assert_success(&fast);
    assert_eq!(
        fast.stdout, baseline.stdout,
        "--no-deps output changed when dependency inputs became unreadable"
    );
    assert_eq!(document(&fast)["resolve"], Value::Null);

    let default = fixture.run(&["metadata"]);
    assert_eq!(default.status.code(), Some(2), "{}", stderr(&default));
    assert!(default.stdout.is_empty());
}

#[test]
fn an_incomplete_graph_still_prints_json_and_exits_one() {
    let fixture = Fixture::graph();
    fixture.remove_project_path("entry/oh-package-lock.json5");
    let output = fixture.run(&["metadata"]);
    assert_eq!(output.status.code(), Some(1));
    let document = document(&output);
    let resolve = &document["resolve"];
    assert_eq!(resolve["complete"], json!(false));
    assert!(
        resolve["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue["code"] == json!("lock-missing"))
    );
    // The manifest evidence still resolves the edge, but the graph is honestly
    // incomplete and stderr explains it.
    assert_eq!(
        edge(&document, "entry", "dayjs")["status"],
        json!("resolved")
    );
    assert!(stderr(&output).contains("dependency graph is incomplete"));
}

#[test]
fn require_complete_fails_before_writing_stdout() {
    let fixture = Fixture::graph();
    fixture.remove_project_path("entry/oh-package-lock.json5");
    let output = fixture.run(&["metadata", "--require-complete"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty(), "stdout: {}", stdout(&output));
    assert!(
        stderr(&output).contains("--require-complete"),
        "{}",
        stderr(&output)
    );

    // The flag is meaningless with the phase-1 document and is rejected.
    let conflict = fixture.run(&["metadata", "--no-deps", "--require-complete"]);
    assert_eq!(conflict.status.code(), Some(2));
    assert!(conflict.stdout.is_empty());
    assert!(
        stderr(&conflict).contains("cannot be used with"),
        "{}",
        stderr(&conflict)
    );
}

#[test]
fn unknown_lock_formats_and_conflicts_are_incomplete_not_guessed() {
    let fixture = Fixture::graph();
    fixture.write(
        "entry/oh-package-lock.json5",
        r#"{ lockfileVersion: 99, packages: {} }"#,
    );
    let unknown = fixture.run(&["metadata", "--modules", "entry"]);
    assert_eq!(unknown.status.code(), Some(1));
    let unknown_document = document(&unknown);
    assert_eq!(unknown_document["resolve"]["complete"], json!(false));
    assert!(
        unknown_document["resolve"]["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue["code"] == json!("lock-unsupported"))
    );
    assert_eq!(
        edge(&unknown_document, "entry", "dayjs")["status"],
        json!("unsupported")
    );

    let fixture = Fixture::graph();
    fixture.write(
        "entry/oh-package-lock.json5",
        r#"{
            lockfileVersion: 3,
            packages: {
                "": { name: "entry", version: "1.0.0" },
                "oh_modules/dayjs": { version: "1.11.12" },
                "oh_modules/utils": { version: "2.0.1" },
            },
        }"#,
    );
    let conflict = fixture.run(&["metadata", "--modules", "entry"]);
    assert_eq!(conflict.status.code(), Some(1));
    let conflict_document = document(&conflict);
    let dayjs = edge(&conflict_document, "entry", "dayjs");
    assert_eq!(dayjs["status"], json!("conflict"));
    assert_eq!(dayjs["pkg"], Value::Null);
    assert!(
        conflict_document["resolve"]["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue["code"] == json!("lock-install-conflict"))
    );
}

#[test]
fn a_node_budget_exhausted_by_installed_edges_still_prints_the_document() {
    // More installed copies than the 256-node budget: the refused edges must be
    // reported unresolved inside a complete, parseable document with exit 1,
    // never an internal closure error (exit 2, empty stdout).
    let fixture = Fixture::graph();
    let count = 300;
    let mut declarations = String::new();
    let mut lock_entries = String::new();
    for index in 0..count {
        declarations.push_str(&format!("\"pkg{index}\": \"^1\","));
        lock_entries.push_str(&format!(
            "\"pkg{index}@1.0.0\": {{ name: \"pkg{index}\", version: \"1.0.0\" }},"
        ));
        fixture.write(
            &format!("entry/oh_modules/pkg{index}/oh-package.json5"),
            &format!("{{ name: \"pkg{index}\", version: \"1.0.0\" }}"),
        );
    }
    fixture.write(
        "entry/oh-package.json5",
        &format!("{{ name: \"entry\", version: \"1.0.0\", dependencies: {{{declarations}}} }}"),
    );
    fixture.write(
        "entry/oh-package-lock.json5",
        &format!("{{ lockfileVersion: 3, packages: {{{lock_entries}}} }}"),
    );

    let output = fixture.run(&["metadata", "--modules", "entry"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let document = document(&output);
    let resolve = &document["resolve"];
    assert_eq!(resolve["complete"], json!(false));
    assert!(
        resolve["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue["code"] == json!("graph-budget-exceeded")),
        "{resolve}"
    );
    assert!(
        stderr(&output).contains("incomplete"),
        "{}",
        stderr(&output)
    );

    // Every proven edge still closes over the projected nodes; the budget's
    // refused targets are unresolved instead of naming absent packages.
    let ids = package_ids(&document);
    let node_ids: BTreeSet<&str> = resolve["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| node["id"].as_str().unwrap())
        .collect();
    assert_eq!(node_ids.len(), 256, "the node budget is exactly exhausted");
    let edges: Vec<&Value> = resolve["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|node| node["deps"].as_array().unwrap())
        .collect();
    for edge in &edges {
        if let Some(pkg) = edge["pkg"].as_str() {
            assert!(ids.contains(pkg), "edge pkg {pkg} is not in packages");
            assert!(node_ids.contains(pkg), "edge pkg {pkg} has no node");
        }
    }
    assert_eq!(
        edges
            .iter()
            .filter(|edge| edge["status"] == json!("resolved"))
            .count(),
        255,
        "the accepted installed nodes are resolved"
    );
    assert!(
        edges.iter().any(|edge| edge["status"] != json!("resolved")),
        "the refused edges are unresolved"
    );
}

#[test]
fn a_corrupt_lock_is_a_configuration_error_with_empty_stdout() {
    let fixture = Fixture::graph();
    fixture.write("entry/oh-package-lock.json5", "{ lockfileVersion: 3,");
    let output = fixture.run(&["metadata", "--modules", "entry"]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(output.stdout.is_empty());
    assert!(
        stderr(&output).contains("invalid JSON5"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn an_unreadable_installed_package_is_a_configuration_error() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::graph();
    let manifest = fixture
        .project()
        .join("entry/oh_modules/dayjs/oh-package.json5");
    let mut permissions = fs::metadata(&manifest).unwrap().permissions();
    permissions.set_mode(0o000);
    fs::set_permissions(&manifest, permissions).unwrap();

    // An installed copy the run cannot read is not "missing evidence": it is an
    // input error, so no partial graph may claim the edge is unproven.
    let output = fixture.run(&["metadata", "--modules", "entry"]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(output.stdout.is_empty(), "stdout: {}", stdout(&output));
    assert!(
        stderr(&output).contains("failed to read"),
        "{}",
        stderr(&output)
    );

    // Restore the mode so the fixture teardown can remove the tree.
    let mut permissions = fs::metadata(&manifest).unwrap().permissions();
    permissions.set_mode(0o644);
    fs::set_permissions(&manifest, permissions).unwrap();
}

#[test]
fn a_symlink_that_escapes_the_workspace_is_reported_and_not_read() {
    let fixture = Fixture::graph();
    let outside = fixture.root().join("outside-package");
    fs::create_dir_all(&outside).unwrap();
    fs::write(
        outside.join("oh-package.json5"),
        r#"{ name: "evil", version: "6.6.6", dependencies: { "TOP-SECRET": "^1" } }"#,
    )
    .unwrap();
    std::os::unix::fs::symlink(&outside, fixture.project().join("entry/oh_modules/evil")).unwrap();
    fixture.write(
        "entry/oh-package.json5",
        r#"{
            name: "entry",
            version: "1.0.0",
            dependencies: { dayjs: "^1.11.11", evil: "^6" },
        }"#,
    );
    fixture.write(
        "entry/oh-package-lock.json5",
        r#"{
            lockfileVersion: 3,
            packages: {
                "": { name: "entry", version: "1.0.0" },
                "oh_modules/dayjs": { version: "1.11.13" },
                "oh_modules/evil": { version: "6.6.6" },
            },
        }"#,
    );
    let output = fixture.run(&["metadata", "--modules", "entry"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        !stdout(&output).contains("TOP-SECRET"),
        "the escape's manifest leaked into stdout"
    );
    let document = document(&output);
    assert_eq!(
        document["resolve"]["issues"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|issue| issue["code"] == json!("symlink-escape"))
            .count(),
        1
    );
    assert_eq!(
        edge(&document, "entry", "evil")["status"],
        json!("unsupported")
    );
}

#[test]
fn the_incomplete_document_remains_jq_filterable() {
    let fixture = Fixture::graph();
    fixture.remove_project_path("entry/oh-package-lock.json5");
    let output = fixture.run(&[
        "metadata",
        "--jq",
        "{ complete: .resolve.complete, issues: (.resolve.issues | length) }",
    ]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "filtering must not change completeness"
    );
    assert_eq!(document(&output), json!({ "complete": false, "issues": 1 }));
}

#[test]
fn a_lock_entry_without_an_installed_copy_is_missing_not_available() {
    let fixture = Fixture::graph();
    fixture.remove_project_path("entry/oh_modules/utils");
    let output = fixture.run(&["metadata", "--modules", "entry"]);
    assert_eq!(output.status.code(), Some(1));
    let document = document(&output);
    let utils = edge(&document, "entry", "utils");
    assert_eq!(utils["status"], json!("missing"));
    assert_eq!(utils["pkg"], Value::Null);
    assert!(
        document["resolve"]["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue["code"] == json!("lock-without-install"))
    );
    assert!(
        !document["packages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|package| package["name"] == json!("@scope/real-utils"))
    );
}

#[test]
fn the_graph_survives_unicode_and_space_project_paths() {
    let fixture = Fixture::graph();
    let original = fixture.install_root();
    let before = fixture.run(&["metadata", "--modules", "entry"]);
    assert_success(&before);
    let renamed = fixture.root().join("graph 工程");
    fs::rename(fixture.project(), &renamed).unwrap();
    let output = fixture.run_in(&renamed, &["metadata", "--modules", "entry"]);
    assert_success(&output);
    let document = document(&output);
    let canonical = renamed.canonicalize().unwrap();
    assert_eq!(
        document["workspace_root"],
        json!(canonical.display().to_string())
    );
    // A relocated project changes only its absolute paths: the same evidence,
    // ids, nodes, edges and completeness come back at the new root.
    let relocated: Value = serde_json::from_str(&stdout(&before).replace(
        &original.display().to_string(),
        &canonical.display().to_string(),
    ))
    .unwrap();
    assert_eq!(relocated, document, "a moved project changed the graph");
    assert_eq!(document["resolve"]["complete"], json!(true));
    assert!(
        edge(&document, "entry", "dayjs")["pkg"]
            .as_str()
            .unwrap()
            .contains("graph 工程")
    );
}

#[test]
fn a_symlinked_lock_that_escapes_is_unsupported_and_not_read() {
    let fixture = Fixture::graph();
    let outside = fixture.root().join("outside-lock.json5");
    fs::write(
        &outside,
        r#"{ lockfileVersion: 3, packages: { "oh_modules/dayjs": { version: "9.9.9", resolved: "TOP-SECRET-LOCK" } } }"#,
    )
    .unwrap();
    fixture.remove_project_path("entry/oh-package-lock.json5");
    std::os::unix::fs::symlink(
        &outside,
        fixture.project().join("entry/oh-package-lock.json5"),
    )
    .unwrap();

    let output = fixture.run(&["metadata", "--modules", "entry"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        !stdout(&output).contains("TOP-SECRET-LOCK"),
        "an escaped lock's content leaked into stdout"
    );
    let document = document(&output);
    assert!(
        document["resolve"]["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue["code"] == json!("lock-unsupported"))
    );
    assert_eq!(
        edge(&document, "entry", "dayjs")["status"],
        json!("unsupported")
    );
}

#[test]
fn a_real_ohpm_store_layout_with_symlinks_is_resolved_by_canonical_identity() {
    // The layout a DevEco 26 `ohpm install` writes: the package lives in the
    // hidden store and `oh_modules/<name>` is a link to it. The projection must
    // follow the link, keep the node inside the workspace and report the
    // store's canonical manifest identity.
    let fixture = Fixture::graph();
    fixture.remove_project_path("entry/oh_modules/dayjs");
    fixture.write(
        "entry/oh_modules/.ohpm/dayjs@1.11.13/oh_modules/dayjs/oh-package.json5",
        r#"{ name: "dayjs", version: "1.11.13" }"#,
    );
    std::os::unix::fs::symlink(
        ".ohpm/dayjs@1.11.13/oh_modules/dayjs",
        fixture.project().join("entry/oh_modules/dayjs"),
    )
    .unwrap();
    // A scoped store container, spelled `@scope+name@version`.
    fixture.write(
        "entry/oh_modules/.ohpm/@ohos+hypium@1.0.25/oh_modules/@ohos/hypium/oh-package.json5",
        r#"{ name: "@ohos/hypium", version: "1.0.25" }"#,
    );
    fixture.remove_project_path("entry/oh_modules/@ohos/hypium");
    std::os::unix::fs::symlink(
        "../.ohpm/@ohos+hypium@1.0.25/oh_modules/@ohos/hypium",
        fixture.project().join("entry/oh_modules/@ohos/hypium"),
    )
    .unwrap();

    let output = fixture.run(&["metadata", "--modules", "entry"]);
    assert_success(&output);
    let document = document(&output);
    assert_eq!(document["resolve"]["complete"], json!(true));
    let dayjs = edge(&document, "entry", "dayjs")["pkg"].as_str().unwrap();
    assert!(
        dayjs.contains(".ohpm/dayjs@1.11.13/oh_modules/dayjs/oh-package.json5"),
        "the store's canonical identity is reported: {dayjs}"
    );
    let hypium = edge(&document, "entry", "@ohos/hypium")["pkg"]
        .as_str()
        .unwrap();
    assert!(hypium.contains(".ohpm/@ohos+hypium@1.0.25/oh_modules/@ohos/hypium"));
    assert!(
        document["packages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|package| package["version"] == json!("1.11.13"))
    );
}

#[test]
fn a_symlinked_local_file_package_is_projected_through_its_canonical_identity() {
    // aarch64 Rust build outputs are commonly exposed to ArkTS through an
    // `oh_modules` link to the package directory that publishes the `.d.ts`.
    // ohpm records the temporary install entry while the canonical manifest
    // lives under the module's source tree, outside any `oh_modules` segment.
    let fixture = Fixture::graph();
    fixture.write(
        "entry/src/main/rs/types/libentry/oh-package.json5",
        r#"{ name: "libentry.so", version: "1.0.0", types: "./Index.d.ts" }"#,
    );
    std::os::unix::fs::symlink(
        "../src/main/rs/types/libentry",
        fixture.project().join("entry/oh_modules/libentry.so"),
    )
    .unwrap();
    fixture.write(
        "entry/oh-package.json5",
        r#"{
            name: "entry",
            version: "1.0.0",
            dependencies: {
                dayjs: "^1.11.11",
                library: "file:../library",
                utils: "npm:@scope/real-utils@^2.0.0",
                "libentry.so": "file:./src/main/rs/types/libentry",
            },
            devDependencies: { "@ohos/hypium": "1.0.25" },
        }"#,
    );
    fixture.write(
        "entry/oh-package-lock.json5",
        r#"{
            lockfileVersion: 3,
            packages: {
                "dayjs@1.11.13": { name: "dayjs", version: "1.11.13" },
                "utils@2.0.1": { name: "@scope/real-utils", version: "2.0.1" },
                "@ohos/hypium@1.0.25": { name: "@ohos/hypium", version: "1.0.25" },
                "libentry.so@src/main/rs/types/libentry": {
                    name: "libentry.so",
                    version: "1.0.0",
                },
            },
        }"#,
    );

    let output = fixture.run(&["metadata", "--modules", "entry"]);
    assert_success(&output);
    let document = document(&output);
    assert_eq!(document["resolve"]["complete"], json!(true));
    let libentry = edge(&document, "entry", "libentry.so");
    assert_eq!(libentry["status"], json!("resolved"));
    let pkg = libentry["pkg"].as_str().unwrap();
    assert!(
        pkg.contains("entry/src/main/rs/types/libentry/oh-package.json5"),
        "the linked package's canonical identity is reported: {pkg}"
    );
    assert!(
        document["packages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|package| package["id"] == json!(pkg)
                && package["source"] == json!("installed")
                && package["name"] == json!("libentry.so")),
        "the linked package is projected as installed"
    );
}

#[test]
fn a_symlinked_file_dependency_to_a_project_module_keeps_module_identity() {
    let fixture = Fixture::graph();
    std::os::unix::fs::symlink(
        "../../library",
        fixture.project().join("entry/oh_modules/library"),
    )
    .unwrap();

    let output = fixture.run(&["metadata", "--modules", "entry"]);
    assert_success(&output);
    let document = document(&output);
    let library = edge(&document, "entry", "library");
    assert_eq!(library["status"], json!("resolved"));
    let pkg = library["pkg"].as_str().unwrap();
    assert_eq!(
        pkg,
        id_of(&fixture.install_root(), "library/oh-package.json5")
    );
    let members: BTreeSet<&str> = document["workspace_members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|member| member.as_str().unwrap())
        .collect();
    assert!(
        members.contains(pkg),
        "a local project module remains a workspace member"
    );
    assert!(
        document["packages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|package| package["id"] == json!(pkg) && package["source"] == json!("module")),
        "the local module is not reclassified as installed"
    );
}

#[test]
fn a_file_module_dependency_still_rejects_an_escaping_installed_symlink() {
    let fixture = Fixture::graph();
    let outside = fixture.root().join("outside-library");
    fs::create_dir_all(&outside).unwrap();
    fs::write(
        outside.join("oh-package.json5"),
        r#"{ name: "outside-library", version: "6.6.6", dependencies: { "TOP-SECRET": "^1" } }"#,
    )
    .unwrap();
    std::os::unix::fs::symlink(&outside, fixture.project().join("entry/oh_modules/library"))
        .unwrap();

    let output = fixture.run(&["metadata", "--modules", "entry"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        !stdout(&output).contains("TOP-SECRET"),
        "the escape's manifest leaked into stdout"
    );
    let document = document(&output);
    assert_eq!(document["resolve"]["complete"], json!(false));
    assert_eq!(
        edge(&document, "entry", "library")["status"],
        json!("unsupported")
    );
    assert_eq!(
        document["resolve"]["issues"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|issue| issue["code"] == json!("symlink-escape"))
            .count(),
        1
    );
}

#[test]
fn a_manifest_file_symlink_that_escapes_the_workspace_is_not_read() {
    let fixture = Fixture::graph();
    let outside = fixture.root().join("outside-manifest.json5");
    fs::write(
        &outside,
        r#"{ name: "evil", version: "6.6.6", dependencies: { "TOP-SECRET": "^1" } }"#,
    )
    .unwrap();
    fs::create_dir_all(fixture.project().join("entry/oh_modules/evil")).unwrap();
    std::os::unix::fs::symlink(
        &outside,
        fixture
            .project()
            .join("entry/oh_modules/evil/oh-package.json5"),
    )
    .unwrap();
    fixture.write(
        "entry/oh-package.json5",
        r#"{
            name: "entry",
            version: "1.0.0",
            dependencies: { dayjs: "^1.11.11", evil: "^6" },
        }"#,
    );
    fixture.write(
        "entry/oh-package-lock.json5",
        r#"{
            lockfileVersion: 3,
            packages: {
                "dayjs@1.11.13": { name: "dayjs", version: "1.11.13" },
                "evil@6.6.6": { name: "evil", version: "6.6.6" },
            },
        }"#,
    );

    let output = fixture.run(&["metadata", "--modules", "entry"]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(output.stdout.is_empty(), "stdout: {}", stdout(&output));
    assert!(
        stderr(&output).contains("manifest outside the workspace"),
        "{}",
        stderr(&output)
    );
    assert!(
        !stderr(&output).contains("TOP-SECRET"),
        "the escaped manifest's content leaked into stderr"
    );
}

#[test]
fn an_installed_manifest_symlink_must_stay_inside_its_package_directory() {
    let fixture = Fixture::graph();
    fixture.remove_project_path("entry/oh_modules/dayjs/oh-package.json5");
    std::os::unix::fs::symlink(
        fixture.project().join("library/oh-package.json5"),
        fixture
            .project()
            .join("entry/oh_modules/dayjs/oh-package.json5"),
    )
    .unwrap();

    let output = fixture.run(&["metadata", "--modules", "entry"]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(output.stdout.is_empty(), "stdout: {}", stdout(&output));
    assert!(
        stderr(&output).contains("manifest must resolve directly inside its package directory"),
        "{}",
        stderr(&output)
    );
}
