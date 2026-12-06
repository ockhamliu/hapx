//! Fake-oracle process tests: non-zero exit, partial write, timeout and cleanup.
//!
//! Each fake is a real `Contents/bin/format.sh` script, so the production
//! `Oracle` code path is exercised: validation, temporary copy, subprocess,
//! timeout, log capture and `TempDir` disposal. The original input is never
//! passed to the script; assertions check that only the temporary copy changed.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use hapx_format_test_support::Oracle;
#[cfg(unix)]
use hapx_format_test_support::{Case, Category, Classification, Language};

const BUILD: &str = "261.23567.138.36.2600851";

fn product_info(version: &str, name: &str) -> String {
    format!("{{\"name\":\"{name}\",\"version\":\"{version}\",\"buildNumber\":\"{BUILD}\"}}")
}

fn fake_app(root: &Path, script: &str, version: &str, name: &str) -> PathBuf {
    let contents = root
        .join(format!("DevEco-Studio-{version}.app"))
        .join("Contents");
    fs::create_dir_all(contents.join("bin")).expect("bin");
    fs::create_dir_all(contents.join("Resources")).expect("Resources");
    let format_sh = contents.join("bin/format.sh");
    fs::write(&format_sh, format!("#!/bin/sh\n{script}")).expect("format.sh");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&format_sh, fs::Permissions::from_mode(0o755))
            .expect("format.sh permissions");
    }
    fs::write(
        contents.join("Resources/product-info.json"),
        product_info(version, name),
    )
    .expect("product-info");
    format_sh
}

#[cfg(unix)]
fn fake_case(root: &Path, bytes: &[u8]) -> Case {
    let input = root.join("input.ets");
    fs::write(&input, bytes).expect("input");
    Case {
        id: "arkts/one".to_owned(),
        language: Language::Arkts,
        category: Category::Success,
        classification: Classification::Exact,
        tags: vec!["declaration".to_owned()],
        input,
        oracle: root.join("oracle.ets"),
        expected: root.join("expected.ets"),
        input_sha256: String::new(),
        oracle_sha256: String::new(),
        expected_sha256: String::new(),
        ide_build: String::new(),
        args: "-allowDefaults".to_owned(),
        issue: None,
        reason: None,
    }
}

fn setup(
    script: &str,
    timeout: Duration,
    version: &str,
    name: &str,
) -> (tempfile::TempDir, tempfile::TempDir, Oracle) {
    let app = tempfile::tempdir().expect("app tempdir");
    let format_sh = fake_app(app.path(), script, version, name);
    let temp_root = tempfile::tempdir().expect("temp root");
    let oracle = Oracle::from_format_sh(&format_sh)
        .expect("a valid fake DevEco layout")
        .with_timeout(timeout)
        .with_temp_root(temp_root.path());
    (app, temp_root, oracle)
}

#[cfg(unix)]
fn assert_cleaned(temp_root: &tempfile::TempDir) {
    let entries = fs::read_dir(temp_root.path())
        .expect("read temp root")
        .collect::<Result<Vec<_>, _>>()
        .expect("temp root entries");
    assert!(
        entries.is_empty(),
        "temporary directory was not cleaned: {entries:?}"
    );
}

#[test]
#[cfg(unix)]
fn a_successful_run_returns_the_formatter_output_and_keeps_the_input() {
    let (_app, temp_root, oracle) = setup(
        "printf 'formatted\\n' > \"$2\"\n",
        Duration::from_secs(5),
        "26.0.0.851",
        "DevEco Studio",
    );
    let input = tempfile::tempdir().expect("input dir");
    let case = fake_case(input.path(), b"raw\n");
    let output = oracle.format_one(&case).expect("formatter output");
    assert_eq!(output, b"formatted\n");
    assert_eq!(
        fs::read(&case.input).expect("input"),
        b"raw\n",
        "the original input must never be modified"
    );
    assert_cleaned(&temp_root);
}

#[test]
#[cfg(unix)]
fn a_non_zero_exit_is_an_error_not_a_candidate() {
    let (_app, temp_root, oracle) = setup(
        "exit 7\n",
        Duration::from_secs(5),
        "26.0.0.851",
        "DevEco Studio",
    );
    let input = tempfile::tempdir().expect("input dir");
    let case = fake_case(input.path(), b"raw\n");
    let error = oracle.format_one(&case).expect_err("exit 7 must fail");
    assert!(error.contains("exited with"), "{error}");
    assert!(error.contains('7'), "{error}");
    assert_eq!(fs::read(&case.input).expect("input"), b"raw\n");
    assert_cleaned(&temp_root);
}

#[test]
#[cfg(unix)]
fn a_partial_write_on_a_failing_run_is_discarded() {
    let (_app, temp_root, oracle) = setup(
        "printf 'partial write' > \"$2\"\nexit 9\n",
        Duration::from_secs(5),
        "26.0.0.851",
        "DevEco Studio",
    );
    let input = tempfile::tempdir().expect("input dir");
    let case = fake_case(input.path(), b"raw\n");
    let error = oracle
        .format_one(&case)
        .expect_err("partial output must fail");
    assert!(error.contains('9'), "{error}");
    assert_eq!(
        fs::read(&case.input).expect("input"),
        b"raw\n",
        "a partial temporary write must not leak into the input"
    );
    assert_cleaned(&temp_root);
}

#[test]
#[cfg(unix)]
fn a_timeout_kills_the_formatter_and_cleans_up() {
    let (_app, temp_root, oracle) = setup(
        "sleep 30\n",
        Duration::from_millis(300),
        "26.0.0.851",
        "DevEco Studio",
    );
    let input = tempfile::tempdir().expect("input dir");
    let case = fake_case(input.path(), b"raw\n");
    let started = Instant::now();
    let error = oracle.format_one(&case).expect_err("timeout must fail");
    assert!(error.contains("timed out"), "{error}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "timeout took {:?}",
        started.elapsed()
    );
    assert_eq!(fs::read(&case.input).expect("input"), b"raw\n");
    assert_cleaned(&temp_root);
}

#[test]
#[cfg(unix)]
fn the_recorded_invocation_is_the_declared_args_and_a_temporary_file() {
    let (app, temp_root, oracle) = setup(
        "printf '%s\\n' \"$@\" > \"$0.invocation\"\nprintf 'ok\\n' > \"$2\"\n",
        Duration::from_secs(5),
        "26.0.0.851",
        "DevEco Studio",
    );
    let input = tempfile::tempdir().expect("input dir");
    let case = fake_case(input.path(), b"raw\n");
    oracle.format_one(&case).expect("formatter output");
    let recorded = fs::read_to_string(
        app.path()
            .join("DevEco-Studio-26.0.0.851.app/Contents/bin/format.sh.invocation"),
    )
    .expect("recorded invocation");
    let lines = recorded.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 2, "{recorded:?}");
    assert_eq!(lines[0], "-allowDefaults");
    let invocation = Path::new(lines[1]);
    assert!(
        invocation.starts_with(temp_root.path()),
        "the formatter must receive a temporary copy, not the corpus input: {}",
        invocation.display()
    );
    assert_ne!(invocation, case.input.as_path());
    assert_cleaned(&temp_root);
}

#[test]
fn a_missing_or_wrong_format_sh_is_an_error_not_a_skip() {
    let missing = Oracle::from_format_sh(Path::new("/definitely/not/format.sh"));
    assert!(missing.is_err(), "a missing path must fail");

    let plain = tempfile::tempdir().expect("plain");
    let plain_script = plain.path().join("format.sh");
    fs::write(&plain_script, "#!/bin/sh\n").expect("script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&plain_script, fs::Permissions::from_mode(0o755)).expect("mode");
    }
    let not_contents = Oracle::from_format_sh(&plain_script);
    assert!(not_contents.is_err(), "a bare format.sh must fail");
}

#[test]
fn a_product_info_for_another_ide_is_rejected() {
    let app = tempfile::tempdir().expect("app");
    let format_sh = fake_app(app.path(), "exit 0\n", "26.0.0.851", "Some Other IDE");
    let error = Oracle::from_format_sh(&format_sh).expect_err("wrong product must fail");
    assert!(error.contains("not DevEco Studio"), "{error}");
}

#[cfg(unix)]
#[test]
fn a_non_executable_format_sh_is_rejected() {
    use std::os::unix::fs::PermissionsExt;
    let app = tempfile::tempdir().expect("app");
    let format_sh = fake_app(app.path(), "exit 0\n", "26.0.0.851", "DevEco Studio");
    fs::set_permissions(&format_sh, fs::Permissions::from_mode(0o644)).expect("mode");
    let error = Oracle::from_format_sh(&format_sh).expect_err("non-executable must fail");
    assert!(error.contains("not executable"), "{error}");
}

#[test]
fn the_environment_contract_skips_only_when_absent_or_empty() {
    assert!(Oracle::from_env_value(None).expect("unset").is_none());
    assert!(
        Oracle::from_env_value(Some(OsString::from("")))
            .expect("empty")
            .is_none()
    );
    let error = Oracle::from_env_value(Some(OsString::from("/absent/format.sh")))
        .expect_err("a set path must be validated");
    assert!(!error.is_empty());
}

#[test]
fn the_declared_product_info_is_recorded_verbatim() {
    let (_app, _temp_root, oracle) = setup(
        "exit 0\n",
        Duration::from_secs(5),
        "26.0.0.851",
        "DevEco Studio",
    );
    assert_eq!(oracle.identity().product_version, "26.0.0.851");
    assert_eq!(oracle.identity().build_number, BUILD);
    assert_eq!(oracle.identity().build_identity, format!("DS-{BUILD}"));
    assert_eq!(
        oracle.identity().manifest_build(),
        format!("26.0.0.851 (DS-{BUILD})")
    );
}
