//! Reading the output of the `arkts-check` child process.
//!
//! Every end-to-end checker test spawns the binary and inspects
//! `std::process::Output`; these helpers turn that output into something an
//! assertion can compare, and panic with the captured stream when the shape is
//! wrong (a checker that did not print a report is a broken test, not a value).

use std::process::Output;

/// Captured stdout, decoded as UTF-8.
pub fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8")
}

/// Captured stderr, decoded as UTF-8.
pub fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("stderr is UTF-8")
}

/// The exit code, panicking when the process was killed by a signal.
pub fn exit_code(output: &Output) -> i32 {
    output
        .status
        .code()
        .unwrap_or_else(|| panic!("the checker was killed by a signal: {:?}", output.status))
}

/// The `arkts-check` report parsed out of stdout.
pub fn json_report(output: &Output) -> serde_json::Value {
    serde_json::from_str(&stdout(output)).unwrap_or_else(|error| {
        panic!(
            "stdout is not the arkts-check document: {error}\nstdout: {}",
            stdout(output)
        )
    })
}
