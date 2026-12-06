//! End-to-end checks for the global proxy contract.
//!
//! These tests exercise the real binary's argument parsing and startup
//! validation. They never contact a proxy: the commands used here are queries
//! whose only relevant behaviour is whether `Context::new` accepts the
//! configuration.

use std::process::{Command, Output};

fn run(home: &std::path::Path, arguments: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hapx"));
    command
        .args(arguments)
        .env("HAPX_HOME", home)
        .env("NO_COLOR", "1")
        .current_dir(home)
        .stdin(std::process::Stdio::null());
    for name in [
        "HAPX_PROXY",
        "HAPX_PROXY_AUTH",
        "HAPX_PROXY_USER",
        "HAPX_PROXY_PASSWORD",
        "HAPX_PROXY_DOMAIN",
        "HAPX_NO_PROXY",
        "http_proxy",
        "HTTP_PROXY",
        "https_proxy",
        "HTTPS_PROXY",
        "all_proxy",
        "ALL_PROXY",
        "no_proxy",
        "NO_PROXY",
        "npm_config_proxy",
        "npm_config_https_proxy",
        "npm_config_noproxy",
        "NODE_USE_ENV_PROXY",
    ] {
        command.env_remove(name);
    }
    command.output().expect("hapx should start")
}

#[test]
fn an_invalid_proxy_is_a_usage_error_without_the_secret() {
    let home = tempfile::tempdir().unwrap();
    let output = run(
        home.path(),
        &[
            "--proxy",
            "http://proxy-user:sample-secret@proxy.example:99999",
            "config",
            "path",
        ],
    );

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("proxy"), "{stderr}");
    assert!(!stderr.contains("sample-secret"), "{stderr}");
    assert!(!stderr.contains("proxy-user"), "{stderr}");
    assert!(output.stdout.is_empty());
}

#[test]
fn ntlm_configuration_is_accepted_without_leaking_credentials() {
    let home = tempfile::tempdir().unwrap();
    let output = run(
        home.path(),
        &[
            "--proxy",
            "http://proxy.example:8080",
            "--proxy-auth",
            "ntlm",
            "--proxy-user",
            "proxy-user",
            "--proxy-password",
            "sample-secret",
            "--proxy-domain",
            "CORP",
            "config",
            "path",
        ],
    );

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!(
            "{}\n",
            home.path().join("config").join("config.toml").display()
        )
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains("sample-secret"), "{stderr}");
    assert!(!stderr.contains("proxy-user"), "{stderr}");
}

#[test]
fn proxy_flags_after_the_subcommand_still_bind() {
    let home = tempfile::tempdir().unwrap();
    let output = run(
        home.path(),
        &["config", "path", "--proxy", "http://proxy.example:8080"],
    );

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!(
            "{}\n",
            home.path().join("config").join("config.toml").display()
        )
    );
}

#[test]
fn no_proxy_cannot_be_combined_with_an_endpoint() {
    let home = tempfile::tempdir().unwrap();
    let output = run(
        home.path(),
        &[
            "--no-proxy",
            "--proxy",
            "http://proxy.example:8080",
            "config",
            "path",
        ],
    );

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("cannot be combined"), "{stderr}");
}

#[test]
fn hapx_environment_ntlm_is_accepted_too() {
    let home = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_hapx"));
    command
        .args(["config", "path"])
        .env("HAPX_HOME", home.path())
        .env("HAPX_PROXY", "http://proxy.example:8080")
        .env("HAPX_PROXY_AUTH", "ntlm")
        .env("HAPX_PROXY_USER", "proxy-user")
        .env("HAPX_PROXY_PASSWORD", "sample-secret")
        .current_dir(home.path());
    for name in [
        "http_proxy",
        "HTTP_PROXY",
        "https_proxy",
        "HTTPS_PROXY",
        "all_proxy",
        "ALL_PROXY",
        "no_proxy",
        "NO_PROXY",
    ] {
        command.env_remove(name);
    }
    let output = command.output().unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains("sample-secret"), "{stderr}");
    assert!(!stderr.contains("proxy-user"), "{stderr}");
}
