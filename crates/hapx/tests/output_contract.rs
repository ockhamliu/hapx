#[path = "support/coverage_process.rs"]
mod coverage_process;

use std::process::Output;

fn run(home: &std::path::Path, arguments: &[&str]) -> Output {
    run_with_selection_env(home, arguments, None)
}

fn run_with_selection_env(
    home: &std::path::Path,
    arguments: &[&str],
    selection: Option<&str>,
) -> Output {
    coverage_process::hapx()
        .args(arguments)
        .env("HAPX_HOME", home)
        .env("OHOS_HDC_SERVER_PORT", "0")
        .current_dir(home)
        .stdin(std::process::Stdio::null())
        .env_remove("HAPX_TOOLCHAIN")
        .env_remove("HAPX_CONFIG_DIR")
        .env_remove("HAPX_DATA_DIR")
        .env_remove("HAPX_CACHE_DIR")
        .env_remove("HAPX_STATE_DIR")
        .env_remove("HAPX_RUNTIME_DIR")
        .envs(selection.map(|value| ("HAPX_TOOLCHAIN", value)))
        .output()
        .expect("hapx should start")
}

#[test]
fn quiet_keeps_query_results_on_stdout() {
    let home = tempfile::tempdir().unwrap();
    let output = run(
        home.path(),
        &["--quiet", "--color", "never", "config", "path"],
    );

    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!(
            "{}\n",
            home.path().join("config").join("config.toml").display()
        )
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn status_uses_stderr_and_obeys_explicit_color_modes() {
    let home = tempfile::tempdir().unwrap();
    let colored = run(
        home.path(),
        &["--color", "always", "self", "reset", "--dry-run"],
    );
    let plain = run(
        home.path(),
        &["--color", "never", "self", "reset", "--dry-run"],
    );

    assert!(colored.status.success());
    assert!(!colored.stdout.contains(&0x1b));
    assert!(colored.stderr.contains(&0x1b));
    assert!(plain.status.success());
    assert!(!plain.stdout.contains(&0x1b));
    assert_eq!(
        String::from_utf8(plain.stderr).unwrap(),
        "  Finished dry run; no files removed\n"
    );
}

#[test]
fn auto_mode_is_plain_when_output_is_captured() {
    let home = tempfile::tempdir().unwrap();
    let output = run(home.path(), &["self", "reset", "--dry-run"]);

    assert!(output.status.success());
    assert!(!output.stdout.contains(&0x1b));
    assert!(!output.stderr.contains(&0x1b));
    assert!(!output.stderr.contains(&b'\r'));
}

#[test]
fn json_is_a_flag_and_jq_is_an_alternative_filter() {
    let home = tempfile::tempdir().unwrap();
    let json = run(home.path(), &["template", "list", "--json"]);
    assert!(json.status.success());
    let value: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(value.as_array().unwrap().len(), 3);

    let jq = run(home.path(), &["template", "list", "--jq", ".[0].name"]);
    assert!(jq.status.success());
    assert_eq!(jq.stdout, b"application-arkts\n");

    let value_is_not_consumed = run(home.path(), &["template", "list", "--json", "name"]);
    assert!(!value_is_not_consumed.status.success());
    assert!(String::from_utf8_lossy(&value_is_not_consumed.stderr).contains("unexpected argument"));

    let conflict = run(home.path(), &["template", "list", "--json", "--jq", "."]);
    assert!(!conflict.status.success());
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("cannot be used with"));
}

#[test]
fn invalid_jq_reports_why_without_running_the_command() {
    let home = tempfile::tempdir().unwrap();
    let output = run(home.path(), &["device", "list", "--jq", ".name =="]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("invalid --jq expression"), "{error}");
    assert!(error.contains("line 1, column"), "{error}");
    assert!(error.contains("command was not run"), "{error}");
}

#[test]
fn jq_runtime_errors_list_the_result_fields_without_partial_stdout() {
    let home = tempfile::tempdir().unwrap();
    let output = run(home.path(), &["template", "list", "--jq", ".name"]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("--jq evaluation failed"), "{error}");
    assert!(error.contains("available top-level fields"), "{error}");
    assert!(error.contains("name (string: Template name)"), "{error}");
    assert!(error.contains("description"), "{error}");
}

#[test]
fn lint_file_output_cannot_silently_ignore_json_or_jq() {
    let home = tempfile::tempdir().unwrap();
    for structured in ["--json", "--jq"] {
        let mut arguments = vec!["lint", "--output-path", "report.json", structured];
        if structured == "--jq" {
            arguments.push(".");
        }
        let output = run(home.path(), &arguments);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("cannot be used with"));
    }
}

const TOOLCHAIN: &str = "api-22-clt-6.0.2.123";

fn toolchain_fixture(home: &std::path::Path) -> std::path::PathBuf {
    let registration = home.join("data").join("toolchains").join(TOOLCHAIN);
    let root = registration.join("clt");
    std::fs::create_dir_all(root.join("sdk/default")).unwrap();
    std::fs::create_dir_all(registration.join("jre")).unwrap();
    std::fs::write(
        root.join("sdk/default/sdk-pkg.json"),
        r#"{"data":{"version":"22"}}"#,
    )
    .unwrap();
    std::fs::write(root.join("version.txt"), "# Version: 6.0.2.123\n").unwrap();
    registration
}

#[test]
fn toolchain_queries_have_exact_cargo_style_text_and_unchanged_json() {
    let home = tempfile::Builder::new()
        .prefix("hapx 显示 with spaces ")
        .tempdir()
        .unwrap();
    let registration = toolchain_fixture(home.path());
    let root = registration.display();
    for action in ["list", "check"] {
        let output = run(
            home.path(),
            &["--toolchain", TOOLCHAIN, "toolchain", "component", action],
        );
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(text.lines().count(), 4, "{text}");
        assert_eq!(
            text.lines()
                .next()
                .unwrap()
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["NAME", "PATH", "STATUS"]
        );
        for (name, status) in [("ide", "missing"), ("clt", "ok"), ("jre", "ok")] {
            let row = text
                .lines()
                .find(|line| line.trim_start().starts_with(&format!("{name} ")))
                .unwrap();
            assert!(
                row.contains(&registration.join(name).display().to_string()),
                "{row}"
            );
            assert!(row.trim_end().ends_with(status), "{row}");
        }
    }
    let cases = [
        (vec!["toolchain", "list"], format!("{TOOLCHAIN}\n")),
        (
            vec!["toolchain", "view", TOOLCHAIN],
            format!("{TOOLCHAIN}\nkind: clt\nsdk: 22\nmain: 6.0.2.123\nstatus: ok\npath: {root}\n"),
        ),
        (
            vec!["--toolchain", TOOLCHAIN, "toolchain", "current"],
            format!("{TOOLCHAIN}\n"),
        ),
        (
            vec![
                "--toolchain",
                TOOLCHAIN,
                "toolchain",
                "component",
                "view",
                "clt",
            ],
            format!(
                "clt\npath: {}\nstatus: ok\n",
                registration.join("clt").display()
            ),
        ),
    ];
    for (args, expected) in cases {
        let plain = run(home.path(), &args);
        assert!(plain.status.success(), "{:?}", plain);
        assert_eq!(String::from_utf8(plain.stdout).unwrap(), expected);
        assert!(plain.stderr.is_empty());
        let mut quiet_args = vec!["--quiet"];
        quiet_args.extend(&args);
        let quiet = run(home.path(), &quiet_args);
        assert!(quiet.status.success());
        assert_eq!(String::from_utf8(quiet.stdout).unwrap(), expected);
        assert!(quiet.stderr.is_empty());
        let mut json_args = args;
        json_args.push("--json");
        let json = run(home.path(), &json_args);
        assert!(json.status.success());
        let value: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
        assert!(value.is_array() || value.is_object());
        assert!(json.stderr.is_empty());
    }
    let json = run(home.path(), &["toolchain", "list", "--json"]);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&json.stdout).unwrap(),
        serde_json::json!([
            {"name": TOOLCHAIN, "status": "ok", "path": registration}
        ])
    );
}

#[test]
fn reset_plan_and_paths_are_records_on_stdout_and_quiet_retains_plan() {
    let home = tempfile::tempdir().unwrap();
    let paths = run(home.path(), &["self", "paths"]);
    let text = String::from_utf8(paths.stdout).unwrap();
    assert!(paths.status.success());
    assert!(paths.stderr.is_empty());
    assert_eq!(text.lines().count(), 7, "{text}");
    assert!(
        text.lines()
            .next()
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>()
            == ["KIND", "PATH"],
        "{text}"
    );
    for kind in [
        "config-file",
        "config-dir",
        "data-dir",
        "cache-dir",
        "state-dir",
        "runtime-dir",
    ] {
        assert!(text.contains(kind), "{text}");
    }
    assert!(!text.contains("OVERRIDE"));
    let normal = run(home.path(), &["self", "reset", "--dry-run"]);
    let quiet = run(home.path(), &["--quiet", "self", "reset", "--dry-run"]);
    assert!(normal.status.success() && quiet.status.success());
    assert_eq!(normal.stdout, quiet.stdout);
    assert!(!quiet.stdout.is_empty());
    assert!(quiet.stderr.is_empty());
    assert!(String::from_utf8_lossy(&normal.stdout).contains("\npath: "));
    assert!(
        !home.path().join("data").exists(),
        "dry run must not create or remove data"
    );
}

#[cfg(unix)]
#[test]
fn lint_text_is_stderr_json_is_stdout_and_tool_logs_cannot_pollute_results() {
    use std::os::unix::fs::PermissionsExt as _;
    let home = tempfile::tempdir().unwrap();
    let registration = toolchain_fixture(home.path());
    let root = registration.join("clt");
    let node = root.join("tool/node/bin/node");
    std::fs::create_dir_all(node.parent().unwrap()).unwrap();
    std::fs::create_dir_all(root.join("plugins/codelinter")).unwrap();
    std::fs::write(root.join("plugins/codelinter/index.js"), "").unwrap();
    std::fs::write(&node, r##"#!/bin/sh
printf 'tool progress\n'
printf 'tool detail\n' >&2
while [ "$#" -gt 0 ]; do
    if [ "$1" = '--output' ]; then
        shift
        printf '%s' '[{"file":"entry/测试.ets","line":2,"column":3,"ruleName":"example","message":"fix this"}]' > "$1"
        exit 0
    fi
    shift
done
exit 1
"##).unwrap();
    std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(home.path().join("build-profile.json5"), "{ modules: [] }").unwrap();
    std::fs::write(home.path().join("code-linter.json5"), "{}").unwrap();
    // The existing linter owns its report path; isolate TMPDIR for the child.
    let invoke = |extra: &[&str]| {
        let mut args = vec!["--toolchain", TOOLCHAIN, "lint"];
        args.extend(extra);
        coverage_process::hapx()
            .args(args)
            .current_dir(home.path())
            .env("HAPX_HOME", home.path())
            .env("TMPDIR", home.path())
            .env_remove("HAPX_TOOLCHAIN")
            .env_remove("HAPX_CONFIG_DIR")
            .env_remove("HAPX_DATA_DIR")
            .env_remove("HAPX_CACHE_DIR")
            .env_remove("HAPX_STATE_DIR")
            .env_remove("HAPX_RUNTIME_DIR")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    };
    for extra in [vec![], vec!["--quiet"]] {
        let text = invoke(&extra);
        assert!(text.status.success(), "{text:?}");
        assert!(
            text.stdout.is_empty(),
            "human findings are stderr's, not stdout's"
        );
        let findings = String::from_utf8(text.stderr).unwrap();
        assert!(
            findings.starts_with("example: fix this\n"),
            "the shared block title carries the facts it has, without an invented severity: {findings}"
        );
        assert!(
            findings.contains("--> entry/测试.ets:2:3"),
            "the block names the reported position: {findings}"
        );
        assert!(
            findings.contains("the diagnostic has no usable source range"),
            "a source the fixture never wrote degrades to a position-only block: {findings}"
        );
        assert!(!findings.contains('\u{1b}'), "{findings:?}");
    }
    let json = invoke(&["--json"]);
    assert!(json.status.success());
    let value: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(value[0]["message"], "fix this");
    assert!(json.stderr.is_empty());
    let verbose = invoke(&["--json", "--verbose"]);
    assert!(verbose.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&verbose.stdout).unwrap(),
        value
    );
    let logs = String::from_utf8(verbose.stderr).unwrap();
    assert!(
        logs.contains("Running") && logs.contains("tool progress") && logs.contains("tool detail")
    );
    std::fs::write(&node, "#!/bin/sh\nprintf 'failure output\n'\nexit 7\n").unwrap();
    let failure = invoke(&["--json"]);
    assert!(!failure.status.success());
    assert!(failure.stdout.is_empty());
    assert!(String::from_utf8_lossy(&failure.stderr).contains("failure output"));
}

/// The real Code Linter shape (`filePath` + `messages`) renders through the
/// shared Cargo/rustc block: severity colour, rule, position, excerpt and
/// caret, on stderr; the machine document is unchanged.
#[cfg(unix)]
#[test]
fn lint_human_findings_use_the_shared_coded_block_and_keep_machine_output() {
    use std::os::unix::fs::PermissionsExt as _;
    let home = tempfile::tempdir().unwrap();
    let registration = toolchain_fixture(home.path());
    let root = registration.join("clt");
    let node = root.join("tool/node/bin/node");
    std::fs::create_dir_all(node.parent().unwrap()).unwrap();
    std::fs::create_dir_all(root.join("plugins/codelinter")).unwrap();
    std::fs::write(root.join("plugins/codelinter/index.js"), "").unwrap();
    std::fs::write(
        &node,
        r##"#!/bin/sh
while [ "$#" -gt 0 ]; do
    if [ "$1" = '--output' ]; then
        shift
        printf '%s' '[{"filePath":"entry/测试.ets","messages":[{"line":1,"column":10,"severity":"error","message":"Unexpected any. Specify a different type.","rule":"@typescript-eslint/no-explicit-any"}]}]' > "$1"
        exit 0
    fi
    shift
done
exit 1
"##,
    )
    .unwrap();
    std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(home.path().join("build-profile.json5"), "{ modules: [] }").unwrap();
    std::fs::write(home.path().join("code-linter.json5"), "{}").unwrap();
    std::fs::create_dir_all(home.path().join("entry/src/main/ets/pages")).unwrap();
    std::fs::write(home.path().join("entry/测试.ets"), "const x: any = 2;\n").unwrap();
    let invoke = |extra: &[&str]| {
        let mut args = vec!["--toolchain", TOOLCHAIN, "lint"];
        args.extend(extra);
        coverage_process::hapx()
            .args(args)
            .current_dir(home.path())
            .env("HAPX_HOME", home.path())
            .env("TMPDIR", home.path())
            .env_remove("HAPX_TOOLCHAIN")
            .env_remove("HAPX_CONFIG_DIR")
            .env_remove("HAPX_DATA_DIR")
            .env_remove("HAPX_CACHE_DIR")
            .env_remove("HAPX_STATE_DIR")
            .env_remove("HAPX_RUNTIME_DIR")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    };

    let plain = invoke(&[]);
    assert!(plain.status.success(), "{plain:?}");
    assert!(plain.stdout.is_empty(), "human findings are stderr's");
    let block = String::from_utf8_lossy(&plain.stderr).into_owned();
    assert!(
        block.starts_with("error[@typescript-eslint/no-explicit-any]: Unexpected any."),
        "{block}"
    );
    assert!(
        block.contains("--> entry/测试.ets:1:10"),
        "the path is project-relative: {block}"
    );
    assert!(
        block.contains("1 | const x: any = 2;"),
        "the shared block carries the source excerpt: {block}"
    );
    assert!(
        block.contains(&format!("  | {}^", " ".repeat(9))),
        "the caret marks the reported column: {block}"
    );
    assert!(
        !block.contains('\u{1b}'),
        "redirected stderr is plain: {block:?}"
    );

    let colored = invoke(&["--color", "always"]);
    assert!(colored.status.success(), "{colored:?}");
    let block = String::from_utf8_lossy(&colored.stderr).into_owned();
    assert!(
        block.contains("\u{1b}[31m"),
        "an error is red on the stream it is written to: {block:?}"
    );
    assert!(
        block.contains("\u{1b}[34m"),
        "the location and gutter are blue: {block:?}"
    );

    let machine = invoke(&["--json"]);
    assert!(machine.status.success(), "{machine:?}");
    let value: serde_json::Value = serde_json::from_slice(&machine.stdout).unwrap();
    assert_eq!(value[0]["filePath"], "entry/测试.ets");
    assert_eq!(value[0]["messages"][0]["severity"], "error");
    assert!(
        !String::from_utf8_lossy(&machine.stdout).contains('\u{1b}'),
        "the machine document never carries ANSI"
    );
    assert!(machine.stderr.is_empty());
}

/// Review regression: a flat report without line/column must not become
/// `path:0:0`; the block shows the file alone and says the position is absent
#[cfg(unix)]
#[test]
fn lint_without_coordinates_omits_the_position_instead_of_printing_zero() {
    use std::os::unix::fs::PermissionsExt as _;
    let home = tempfile::tempdir().unwrap();
    let registration = toolchain_fixture(home.path());
    let root = registration.join("clt");
    let node = root.join("tool/node/bin/node");
    std::fs::create_dir_all(node.parent().unwrap()).unwrap();
    std::fs::create_dir_all(root.join("plugins/codelinter")).unwrap();
    std::fs::write(root.join("plugins/codelinter/index.js"), "").unwrap();
    std::fs::write(
        &node,
        r##"#!/bin/sh
while [ "$#" -gt 0 ]; do
    if [ "$1" = '--output' ]; then
        shift
        printf '%s' '[{"file":"entry/测试.ets","message":"fix this","ruleName":"example"}]' > "$1"
        exit 0
    fi
    shift
done
exit 1
"##,
    )
    .unwrap();
    std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(home.path().join("build-profile.json5"), "{ modules: [] }").unwrap();
    std::fs::write(home.path().join("code-linter.json5"), "{}").unwrap();
    std::fs::create_dir_all(home.path().join("entry/src/main/ets/pages")).unwrap();
    std::fs::write(home.path().join("entry/测试.ets"), "const x = 1;\n").unwrap();
    let output = coverage_process::hapx()
        .args(["--toolchain", TOOLCHAIN, "lint"])
        .current_dir(home.path())
        .env("HAPX_HOME", home.path())
        .env("TMPDIR", home.path())
        .env_remove("HAPX_TOOLCHAIN")
        .env_remove("HAPX_CONFIG_DIR")
        .env_remove("HAPX_DATA_DIR")
        .env_remove("HAPX_CACHE_DIR")
        .env_remove("HAPX_STATE_DIR")
        .env_remove("HAPX_RUNTIME_DIR")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let findings = String::from_utf8_lossy(&output.stderr);
    assert!(
        findings.contains("--> entry/测试.ets\n"),
        "the file is anchored alone: {findings}"
    );
    assert!(
        !findings.contains(":0:0"),
        "no fabricated position: {findings}"
    );
    assert!(
        findings.contains("the report carries no usable position; only the file is shown"),
        "{findings}"
    );
}

fn current_selection(home: &std::path::Path) -> serde_json::Value {
    let result = run(home, &["toolchain", "current", "--json"]);
    assert!(result.status.success(), "{result:?}");
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.is_empty(),
        "toolchain current --json wrote to stderr: {stderr}"
    );
    let value: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(value.as_object().unwrap().len(), 4);
    assert!(value.get("root").is_none());
    assert!(value.get("source").is_none());
    assert!(value.get("layers").is_none());
    value
}

#[test]
fn selection_scopes_have_clear_names_and_use_defaults_to_user_project() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path();
    let registration = toolchain_fixture(home);
    std::fs::create_dir_all(home.join("hvigor")).unwrap();
    std::fs::write(home.join("hvigor/hvigor-config.json5"), "{}").unwrap();
    std::fs::write(home.join("build-profile.json5"), "{ modules: [] }").unwrap();
    let command = |args: &[&str]| {
        let output = run(home, args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert!(
            output.stdout.is_empty(),
            "mutation results belong to stderr"
        );
    };
    let initial = current_selection(home);
    assert_eq!(initial["selectedBy"], "onlyRegistered");
    assert_eq!(initial["path"], serde_json::json!(registration));
    assert_eq!(
        initial["configuredSelections"],
        serde_json::json!({
            "projectLocal": null, "projectShared": null, "userProject": null, "userDefault": null,
        })
    );
    command(&["toolchain", "default", TOOLCHAIN]);
    assert_eq!(current_selection(home)["selectedBy"], "userDefault");
    let default_text = run(home, &["toolchain", "default"]);
    assert_eq!(
        default_text.stdout,
        run(home, &["toolchain", "current"]).stdout
    );

    // No --save, a bare --save, and the explicit new/legacy spelling all persist
    // the same user-owned project record without creating project config files.
    for save in [
        vec![],
        vec!["--save"],
        vec!["--save", "user-project"],
        vec!["--save", "home"],
    ] {
        let mut args = vec!["toolchain", "use", TOOLCHAIN];
        args.extend(save);
        command(&args);
        let value = current_selection(home);
        assert_eq!(value["selectedBy"], "userProject");
        assert_eq!(value["configuredSelections"]["userProject"], TOOLCHAIN);
        assert!(!home.join(".hapx/config.toml").exists());
        assert!(!home.join(".hapx/config.local.toml").exists());
        let stored: toml::Value = std::fs::read_to_string(home.join("config/config.toml"))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(
            stored["overrides"][home.canonicalize().unwrap().to_str().unwrap()]["toolchain"]
                .as_str(),
            Some(TOOLCHAIN)
        );
        command(&["toolchain", "unset"]);
        assert_eq!(current_selection(home)["selectedBy"], "userDefault");
        assert!(current_selection(home)["configuredSelections"]["userProject"].is_null());
    }
    command(&["toolchain", "use", TOOLCHAIN]);
    for scope in ["project-shared", "config"] {
        command(&["toolchain", "use", TOOLCHAIN, "--save", scope]);
        let value = current_selection(home);
        assert_eq!(value["selectedBy"], "projectShared");
        assert_eq!(value["configuredSelections"]["projectShared"], TOOLCHAIN);
        assert!(home.join(".hapx/config.toml").is_file());
        for local in ["project-local", "local-config"] {
            command(&["toolchain", "use", TOOLCHAIN, "--save", local]);
            let value = current_selection(home);
            assert_eq!(value["selectedBy"], "projectLocal");
            assert_eq!(value["configuredSelections"]["projectLocal"], TOOLCHAIN);
            assert_eq!(value["configuredSelections"]["projectShared"], TOOLCHAIN);
            assert_eq!(value["configuredSelections"]["userProject"], TOOLCHAIN);
            let explicit = run(
                home,
                &["--toolchain", TOOLCHAIN, "toolchain", "current", "--json"],
            );
            assert!(explicit.status.success());
            let explicit: serde_json::Value = serde_json::from_slice(&explicit.stdout).unwrap();
            assert_eq!(explicit["selectedBy"], "commandLine");
            let environment =
                run_with_selection_env(home, &["toolchain", "current", "--json"], Some(TOOLCHAIN));
            assert!(environment.status.success());
            let environment: serde_json::Value =
                serde_json::from_slice(&environment.stdout).unwrap();
            assert_eq!(environment["selectedBy"], "environment");
            let explicit = run_with_selection_env(
                home,
                &["--toolchain", TOOLCHAIN, "toolchain", "current", "--json"],
                Some("invalid-environment-selection"),
            );
            assert!(explicit.status.success());
            let explicit: serde_json::Value = serde_json::from_slice(&explicit.stdout).unwrap();
            assert_eq!(explicit["selectedBy"], "commandLine");
            command(&["toolchain", "unset", "--save", local]);
            assert_eq!(current_selection(home)["selectedBy"], "projectShared");
        }
        command(&["toolchain", "unset", "--save", scope]);
        assert_eq!(current_selection(home)["selectedBy"], "userProject");
    }
    command(&["toolchain", "unset", "--save", "user-project"]);
    assert_eq!(current_selection(home)["selectedBy"], "userDefault");
    let jq = run(home, &["toolchain", "current", "--jq", ".selectedBy"]);
    assert!(jq.status.success());
    assert_eq!(jq.stdout, b"userDefault\n");
    for subcommand in ["use", "unset"] {
        let help = run(home, &["toolchain", subcommand, "--help"]);
        assert!(help.status.success());
        let help = String::from_utf8(help.stdout).unwrap();
        for scope in ["user-project", "project-shared", "project-local"] {
            assert!(help.contains(scope), "{help}");
        }
        let invalid = run(home, &["toolchain", subcommand, "--save", "unknown-scope"]);
        assert_eq!(invalid.status.code(), Some(2));
        assert!(invalid.stdout.is_empty());
    }
}

#[cfg(unix)]
#[test]
fn normal_toolchains_hide_ok_but_missing_installations_keep_the_warning() {
    let home = tempfile::tempdir().unwrap();
    toolchain_fixture(home.path());
    let missing = "api-23-clt-6.0.3.1";
    let registration = home.path().join("data/toolchains").join(missing);
    std::fs::create_dir_all(&registration).unwrap();
    std::os::unix::fs::symlink(
        home.path().join("missing installation"),
        registration.join("clt"),
    )
    .unwrap();
    let text = run(home.path(), &["toolchain", "list"]);
    assert!(text.status.success());
    assert!(text.stderr.is_empty());
    assert_eq!(
        String::from_utf8(text.stdout).unwrap(),
        format!("{TOOLCHAIN}\n{missing} (missing)\n")
    );
    let json = run(home.path(), &["toolchain", "list", "--json"]);
    assert!(json.status.success());
    let json: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(json[0]["status"], "ok");
    assert_eq!(json[1]["status"], "missing");
    assert!(json[1].get("path").is_some());
    assert!(json[1].get("root").is_none());
    let selected = run(
        home.path(),
        &["--toolchain", missing, "toolchain", "current"],
    );
    assert!(!selected.status.success());
    assert!(selected.stdout.is_empty());
}

#[cfg(unix)]
#[test]
fn device_and_window_lists_are_tables_while_device_details_remain_records() {
    use std::os::unix::fs::PermissionsExt as _;
    let home = tempfile::tempdir().unwrap();
    let registration = toolchain_fixture(home.path());
    let hdc = registration.join("clt/sdk/default/openharmony/toolchains/hdc");
    std::fs::create_dir_all(hdc.parent().unwrap()).unwrap();
    std::fs::write(&hdc, r#"#!/bin/sh
if [ "$1" = list ] && [ "$2" = targets ]; then
    printf 'DEMO-SERIAL Connected\n'
    exit 0
fi
case "$*" in
    *hidumper*) printf 'WindowName DisplayId Pid WinId Type\nMainWindow 0 100 10 1\nHiddenWindow 0 101 11 0\n';;
    *const.product.name*) printf 'Demo Phone\n';;
    *const.product.devicetype*) printf 'phone\n';;
    *const.product.software.version*) printf 'HarmonyOS 6.1.1(24)\n';;
    *) exit 1;;
esac
"#).unwrap();
    std::fs::set_permissions(&hdc, std::fs::Permissions::from_mode(0o755)).unwrap();
    let query = |args: &[&str]| {
        let mut all = vec!["--toolchain", TOOLCHAIN];
        all.extend(args);
        let output = run(home.path(), &all);
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert!(output.stderr.is_empty());
        String::from_utf8(output.stdout).unwrap()
    };
    let list = query(&["device", "list"]);
    assert!(list.lines().next().unwrap().contains("NAME"));
    assert!(list.lines().next().unwrap().contains("SERIAL"));
    assert!(list.contains("Demo Phone") && list.contains("DEMO-SERIAL"));
    assert_eq!(list.lines().count(), 2);
    assert_eq!(query(&["--quiet", "device", "list"]), list);
    assert_eq!(
        query(&["device", "view"]),
        "Demo Phone\nserial: DEMO-SERIAL\nkind: device\ndevice-type: phone\nos-version: 6.1.1(24)\n"
    );
    let device_json = serde_json::json!([{"name":"Demo Phone","serial":"DEMO-SERIAL","kind":"device","deviceType":"phone","osVersion":"6.1.1(24)"}]);
    for args in [
        vec!["device", "list", "--json"],
        vec!["device", "view", "--json"],
    ] {
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&query(&args)).unwrap(),
            device_json
        );
    }
    let windows = query(&["ui", "window", "list"]);
    assert!(windows.lines().next().unwrap().contains("DISPLAY ID"));
    assert!(windows.contains("MainWindow"));
    assert!(!windows.contains("HiddenWindow"));
    assert_eq!(windows.lines().count(), 2);
    assert_eq!(query(&["--quiet", "ui", "window", "list"]), windows);
    let windows_json: serde_json::Value =
        serde_json::from_str(&query(&["ui", "window", "list", "--json"])).unwrap();
    assert_eq!(
        windows_json,
        serde_json::json!([{"name":"MainWindow","displayId":"0","pid":"100","windowId":"10","type":"1"}])
    );
    let all = query(&["ui", "window", "list", "--all"]);
    assert_eq!(all.lines().count(), 3);
    assert!(all.contains("HiddenWindow"));
}

#[cfg(unix)]
#[test]
fn component_paths_reference_registration_entries_even_for_external_or_missing_roots() {
    let home = tempfile::tempdir().unwrap();
    let registration = toolchain_fixture(home.path());
    let external = home.path().join("External DevEco Installation");
    std::fs::rename(registration.join("clt"), &external).unwrap();
    std::os::unix::fs::symlink(&external, registration.join("clt")).unwrap();
    let external_jre = home.path().join("External JRE");
    std::fs::rename(registration.join("jre"), &external_jre).unwrap();
    std::os::unix::fs::symlink(&external_jre, registration.join("jre")).unwrap();
    for command in [
        vec!["list"],
        vec!["check"],
        vec!["view", "clt"],
        vec!["check", "jre"],
    ] {
        let mut args = vec!["--toolchain", TOOLCHAIN, "toolchain", "component"];
        args.extend(command);
        args.push("--json");
        let output = run(home.path(), &args);
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(!text.contains("External DevEco Installation"));
        assert!(!text.contains("External JRE"));
        let records: serde_json::Value = serde_json::from_str(&text).unwrap();
        for record in records.as_array().unwrap() {
            let name = record["name"].as_str().unwrap();
            assert_eq!(record["path"], serde_json::json!(registration.join(name)));
            assert_eq!(
                record["status"],
                if name == "ide" { "missing" } else { "ok" }
            );
            assert!(record.get("root").is_none());
        }
    }
    let output = run(
        home.path(),
        &[
            "--toolchain",
            TOOLCHAIN,
            "toolchain",
            "component",
            "view",
            "clt",
        ],
    );
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!(
            "clt\npath: {}\nstatus: ok\n",
            registration.join("clt").display()
        )
    );
}

#[cfg(unix)]
#[test]
fn emulator_start_discards_agreements_and_accepts_only_when_explicit() {
    use std::os::unix::fs::PermissionsExt as _;
    let home = tempfile::tempdir().unwrap();
    let registration = toolchain_fixture(home.path());
    let root = registration.join("clt");
    let deployed = home.path().join(".Huawei/Emulator/deployed/test");
    std::fs::create_dir_all(&deployed).unwrap();
    std::fs::write(deployed.join("config.ini"), "name=test\n").unwrap();
    let record = home.path().join("commands");
    let emulator = root.join("tools/emulator/Emulator");
    std::fs::create_dir_all(emulator.parent().unwrap()).unwrap();
    std::fs::write(
        &emulator,
        format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{}'
case "$1" in
-list) printf '[]';;
-license)
 if read -r answer; then printf 'unexpected stdin'; exit 99; fi
 if [ "$2" = accept ]; then printf 'private agreement text' >&2; exit 3; fi
 printf 'There are 2 license agreements that need to be reviewed.\nLicense check aborted by user.';;
-start|-hvd)
 if read -r answer; then printf 'unexpected stdin'; exit 99; fi
 printf 'private agreement text'; printf 'private agreement text' >&2; exit 1;;
*) printf 'unexpected command' >&2; exit 99;;
esac
"#,
            record.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&emulator, std::fs::Permissions::from_mode(0o755)).unwrap();
    let hdc = root.join("sdk/default/openharmony/toolchains/hdc");
    std::fs::create_dir_all(hdc.parent().unwrap()).unwrap();
    std::fs::write(&hdc, "#!/bin/sh\nprintf '[Empty]'\n").unwrap();
    std::fs::set_permissions(&hdc, std::fs::Permissions::from_mode(0o755)).unwrap();
    for accept in [true, false] {
        std::fs::write(&record, "").unwrap();
        let mut args = vec!["--toolchain", TOOLCHAIN, "emulator", "start", "test"];
        if accept {
            args.push("--accept-agreements");
        }
        let result = coverage_process::hapx()
            .args(&args)
            .env("HOME", home.path())
            .env("HAPX_HOME", home.path())
            .env_remove("HAPX_TOOLCHAIN")
            .env_remove("HAPX_CONFIG_DIR")
            .env_remove("HAPX_DATA_DIR")
            .env_remove("HAPX_CACHE_DIR")
            .env_remove("HAPX_STATE_DIR")
            .env_remove("HAPX_RUNTIME_DIR")
            .current_dir(home.path())
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
        let error = String::from_utf8(result.stderr).unwrap();
        assert!(error.len() < 512, "{error}");
        assert!(!error.contains("private agreement text"));
        if !accept {
            assert!(error.contains("--accept-agreements"), "{error}");
        }
        let commands = std::fs::read_to_string(&record).unwrap();
        if accept {
            assert_eq!(commands, "-list -details\n-license accept\n");
            assert!(!home.path().join("runtime").exists());
        } else {
            let commands = commands.lines().collect::<Vec<_>>();
            assert_eq!(commands.len(), 3, "{commands:?}");
            assert_eq!(commands[0], "-list -details");
            assert!(commands[1].starts_with("-start test -hdcPort "));
            assert!(commands[2].starts_with("-hvd test -path "));
            assert!(
                commands
                    .iter()
                    .all(|command| !command.starts_with("-license"))
            );
        }
        assert!(!home.path().join("state/logs").exists());
    }
}

#[test]
fn component_selection_requires_an_explicit_exact_registered_toolchain() {
    let home = tempfile::tempdir().unwrap();
    toolchain_fixture(home.path());
    for action in [vec!["list"], vec!["view", "clt"]] {
        let mut args = vec!["toolchain", "component"];
        args.extend(action);
        let missing = run(home.path(), &args);
        assert!(!missing.status.success());
        assert!(String::from_utf8_lossy(&missing.stderr).contains("--toolchain NAME is required"));
        args.extend(["--toolchain", TOOLCHAIN]);
        assert!(run(home.path(), &args).status.success());
    }
    for owner in ["api", "missing"] {
        let output = run(
            home.path(),
            &["toolchain", "component", "list", "--toolchain", owner],
        );
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }
    let legacy = run(home.path(), &["toolchain", TOOLCHAIN, "component", "list"]);
    assert!(!legacy.status.success());
    assert!(legacy.stdout.is_empty());
}

#[cfg(unix)]
#[test]
fn component_selection_keeps_missing_installations_inspectable_and_cleanable() {
    let home = tempfile::tempdir().unwrap();
    let registration = toolchain_fixture(home.path());
    std::fs::remove_dir_all(registration.join("clt")).unwrap();
    let missing = home.path().join("removed-installation");
    std::os::unix::fs::symlink(&missing, registration.join("clt")).unwrap();
    std::os::unix::fs::symlink(TOOLCHAIN, registration.parent().unwrap().join("default")).unwrap();
    for owner in [TOOLCHAIN, "default"] {
        for action in ["view", "check"] {
            let output = run(
                home.path(),
                &[
                    "toolchain",
                    "component",
                    action,
                    "clt",
                    "--toolchain",
                    owner,
                    "--json",
                ],
            );
            assert!(output.status.success(), "{output:?}");
            let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(value[0]["status"], "missing");
        }
    }
    for dry_run in [true, false] {
        let mut args = vec![
            "toolchain",
            "component",
            "unlink",
            "clt",
            "--toolchain",
            TOOLCHAIN,
        ];
        if dry_run {
            args.push("--dry-run");
        }
        let output = run(home.path(), &args);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            std::fs::symlink_metadata(registration.join("clt")).is_ok(),
            dry_run
        );
        assert!(registration.join("jre").is_dir());
        assert!(!missing.exists());
    }
}
