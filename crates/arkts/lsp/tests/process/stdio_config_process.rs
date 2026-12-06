//! Opt-in end-to-end against the real `hapx serve lsp --experimental` binary
//! over **stdio** (channel C deliverable 6, the process half).
//!
//! This is `#[ignore]`d, so running it is an explicit request. Every dependency
//! it needs — the `hapx` binary (from `HAPX_BIN` or the workspace build), the
//! project, the data directory and the toolchain name — is therefore
//! **required**: a missing one fails loudly with a `HAPX-SKIP:` line rather
//! than printing a skip and reporting `ok`. When they are present it drives:
//! `initialize` (capabilities include the JSON/JSON5 family), `didOpen` of a
//! real `.json` resource file, `textDocument/completion` and
//! `textDocument/diagnostic` on it, and `shutdown`/`exit` — asserting that
//! stdout carried only JSON-RPC frames.
//!
//! Run it with:
//!
//! ```text
//! HAPX_BIN=/tmp/hapx-target-c/debug/hapx \
//! HAPX_E2E_DATA_DIR="$HOME/Library/Application Support/hapx" \
//! HAPX_E2E_TOOLCHAIN=api-26.0.0.105 \
//! HAPX_E2E_PROJECT="$HOME/Code/MyApplication" \
//!   cargo test -p arkts-lsp --test stdio_config_process -- --ignored --nocapture
//! ```
//!
//! `HAPX_BIN` may be omitted: the workspace binary next to the test executable
//! is then used. Note that `cargo test -p arkts-lsp` does **not** build the
//! `hapx` binary, so a bare `cargo test --workspace` (or an explicit
//! `HAPX_BIN`) is what makes the fallback resolvable.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use arkts_lsp_test_support::optin;

/// The `hapx` binary to drive: `HAPX_BIN` when set (and required to exist),
/// otherwise the workspace build next to the test executable. Missing is a
/// loud failure, never a silent skip.
fn locate_hapx() -> PathBuf {
    optin::required_workspace_binary("HAPX_BIN", "hapx")
}

struct Client {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
}

impl Client {
    fn spawn(
        binary: &Path,
        project: &Path,
        data_dir: &Path,
        cache: &Path,
        toolchain: &str,
    ) -> Client {
        let mut child = Command::new(binary)
            .arg("serve")
            .arg("lsp")
            .arg("--experimental")
            .arg("--project-path")
            .arg(project)
            .current_dir(project)
            .env("HAPX_DATA_DIR", data_dir)
            .env("HAPX_CACHE_DIR", cache)
            // The debug-build protocol trace must not land in the developer's
            // real hapx log directory while a test runs.
            .env("HAPX_STATE_DIR", cache.join("state"))
            .env("HAPX_TOOLCHAIN", toolchain)
            .env_remove("HAPX_HOME")
            .env_remove("HAPX_CONFIG_DIR")
            .env_remove("HAPX_RUNTIME_DIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn hapx");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Client {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    fn send(&mut self, message: &serde_json::Value) {
        let body = serde_json::to_vec(message).expect("serialize");
        write!(self.stdin, "Content-Length: {}\r\n\r\n", body.len()).expect("header");
        self.stdin.write_all(&body).expect("body");
        self.stdin.flush().expect("flush");
    }

    fn read(&mut self) -> serde_json::Value {
        let mut length: Option<usize> = None;
        loop {
            let mut line = String::new();
            let read = self.stdout.read_line(&mut line).expect("read header");
            assert!(read > 0, "the server closed stdout");
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
                length = Some(rest.trim().parse().expect("content length"));
            }
        }
        let length = length.expect("a Content-Length header");
        let mut body = vec![0u8; length];
        self.stdout.read_exact(&mut body).expect("read body");
        serde_json::from_slice(&body).expect("valid JSON-RPC")
    }

    /// Wait for the response with `id`, discarding notifications and other
    /// responses (the server's `client/registerCapability` request included).
    fn response(&mut self, id: i64) -> serde_json::Value {
        loop {
            let message = self.read();
            if message.get("id").and_then(serde_json::Value::as_i64) == Some(id) {
                return message;
            }
        }
    }

    fn request(&mut self, method: &str, params: serde_json::Value) -> serde_json::Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        self.response(id)
    }

    fn notify(&mut self, method: &str, params: serde_json::Value) {
        self.send(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }));
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "requires a real hapx binary, a real project and an installed toolchain"]
fn the_real_hapx_binary_serves_the_json_family_over_stdio() {
    let binary = locate_hapx();
    let project = optin::required_dir("HAPX_E2E_PROJECT");
    let data_dir = optin::required_dir("HAPX_E2E_DATA_DIR");
    let toolchain = optin::required_value("HAPX_E2E_TOOLCHAIN");
    let cache = tempfile::tempdir().expect("cache tempdir");

    let mut client = Client::spawn(&binary, &project, &data_dir, cache.path(), &toolchain);
    let initialize = client.request(
        "initialize",
        serde_json::json!({ "processId": null, "rootUri": null, "capabilities": {} }),
    );
    let capabilities = &initialize["result"]["capabilities"];
    assert!(
        capabilities["completionProvider"]["triggerCharacters"]
            .as_array()
            .is_some_and(|chars| chars.iter().any(|c| c == ".") && chars.iter().any(|c| c == "\"")),
        "the JSON/JSON5 family is advertised: {initialize}"
    );
    assert_eq!(capabilities["hoverProvider"], serde_json::json!(true));
    assert!(
        capabilities["diagnosticProvider"].is_object(),
        "{initialize}"
    );
    client.notify("initialized", serde_json::json!({}));

    // A real element resource file: open it, complete at the root, and pull its
    // diagnostics. Both must be answered from the configuration pipeline.
    let element_rel = "entry/src/main/resources/base/element/string.json";
    let element = project.join(element_rel);
    if !element.is_file() {
        optin::fail_missing(&format!(
            "{element_rel} is not in the project (this test needs an element resource)"
        ));
    }
    let element_uri = arkts_lsp::text::path_to_uri(&element);
    let text = std::fs::read_to_string(&element).expect("read element");
    client.notify(
        "textDocument/didOpen",
        serde_json::json!({
            "textDocument": {
                "uri": element_uri,
                "languageId": "json",
                "version": 1,
                "text": text,
            }
        }),
    );
    let completion = client.request(
        "textDocument/completion",
        serde_json::json!({
            "textDocument": { "uri": element_uri },
            "position": { "line": 0, "character": 2 },
            "context": { "triggerKind": 1 },
        }),
    );
    let result = &completion["result"];
    assert!(
        result["items"].is_array() || result.is_array(),
        "a configuration completion answer, not null: {completion}"
    );

    let diagnostic = client.request(
        "textDocument/diagnostic",
        serde_json::json!({ "textDocument": { "uri": element_uri } }),
    );
    assert_eq!(
        diagnostic["result"]["kind"],
        serde_json::json!("full"),
        "a full pull report: {diagnostic}"
    );
    assert!(
        diagnostic["result"]["resultId"].is_string(),
        "the report carries a result id: {diagnostic}"
    );

    let shutdown = client.request("shutdown", serde_json::Value::Null);
    assert_eq!(shutdown["result"], serde_json::Value::Null);
    client.notify("exit", serde_json::Value::Null);
}
