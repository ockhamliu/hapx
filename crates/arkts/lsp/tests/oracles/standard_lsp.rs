//! Optional end-to-end session against DevEco `standardIndex.js` using only
//! standard LSP 3.17 messages.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

const DRIVER: &str = include_str!("../reference/lsp/standard_lsp_oracle.js");
const BASELINE: &str = include_str!("../reference/lsp/standard_lsp_baseline.json");

// divergence: the signature differs from arkts_lsp_test_support::protocol::request (arity or return type).
/// The baseline-relevant request the driver replays; kept in sync with
/// `tests/reference/lsp/update_standard_lsp_baseline.js` (gap plan §7.7).
fn request() -> Value {
    json!({
        "relativePath": "entry/src/main/ets/pages/Index.ets",
        "source": "const value = 'unterminated",
    })
}

fn run_driver(root: &Path, request: &Value) -> Value {
    let node = root.join("tools/node/bin/node");
    let entry = root.join("plugins/openharmony/ace-server/out/standardIndex/index.js");
    let sdk = root.join("sdk");
    let project =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/project/minimal-valid/project");
    let driver =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reference/lsp/standard_lsp_oracle.js");
    let mut child = Command::new(node)
        .arg(driver)
        .arg("--entry")
        .arg(entry)
        .arg("--project")
        .arg(project)
        .arg("--sdk")
        .arg(sdk)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn standard LSP oracle");
    child
        .stdin
        .take()
        .expect("driver stdin")
        .write_all(request.to_string().as_bytes())
        .expect("write driver request");
    let output = child.wait_with_output().expect("wait for LSP oracle");
    assert!(
        output.status.success(),
        "standard LSP oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("valid LSP oracle JSON")
}

#[test]
fn standard_index_driver_uses_only_standard_lsp_methods() {
    for method in [
        "initialize",
        "initialized",
        "textDocument/didOpen",
        "textDocument/diagnostic",
        "workspace/configuration",
        "shutdown",
        "exit",
    ] {
        assert!(DRIVER.contains(method), "missing standard method: {method}");
    }
    assert!(DRIVER.contains("Content-Length"));
    assert!(!DRIVER.contains("sendRequest(\"aceProject/"));
    assert!(!DRIVER.contains("method: \"aceProject/"));
}

/// The committed standardIndex baseline is schema-complete and pins the
/// minimal-valid fixture's final document diagnostics (gap plan §7.7).
#[test]
fn committed_standard_lsp_baseline_is_complete_and_versioned() {
    let baseline: Value = serde_json::from_str(BASELINE).expect("valid standard LSP baseline");
    assert_eq!(baseline["schemaVersion"], 1);
    assert_eq!(baseline["reference"]["devecoVersion"], "26.0.0.821");
    assert_eq!(
        baseline["reference"]["standardIndexSha256"],
        "7b95eac4b3247ad2aa19eb5bfdf82532cb4fee8bd86d1d686eebf29170dbcf41"
    );
    assert_eq!(baseline["resultId"], "v1");
    assert_eq!(baseline["request"], request(), "the replayed request");

    assert!(
        !baseline["diagnostics"]
            .as_array()
            .expect("diagnostics")
            .is_empty()
    );
    let pushed = baseline["publishDiagnostics"]["diagnostics"]
        .as_array()
        .expect("pushed diagnostics");
    assert!(
        !pushed.is_empty(),
        "the final publishDiagnostics is captured"
    );
    assert_eq!(
        baseline["publishDiagnostics"]["uri"],
        json!("file:///<PROJECT>/entry/src/main/ets/pages/Index.ets")
    );
    for diagnostic in pushed {
        assert!(diagnostic["range"]["start"]["line"].is_u64());
        assert!(diagnostic["message"].is_string());
        assert!(diagnostic["code"].is_u64());
    }
}

#[test]
#[ignore = "requires HAPX_DEVECO_ROOT and starts DevEco standardIndex.js"]
fn standard_index_matches_the_committed_final_diagnostics_baseline() {
    let root = std::env::var_os("HAPX_DEVECO_ROOT")
        .map(PathBuf::from)
        .expect("set HAPX_DEVECO_ROOT to DevEco Studio.app/Contents");
    let response = run_driver(&root, &request());

    assert_eq!(response["schemaVersion"], 1);
    assert_eq!(response["transport"], "textDocument/diagnostic");
    assert_eq!(
        response["documentUri"],
        "file:///<PROJECT>/entry/src/main/ets/pages/Index.ets"
    );
    assert!(response["capabilities"].is_object());
    for diagnostic in response["diagnostics"].as_array().expect("diagnostics") {
        assert!(diagnostic["range"]["start"]["line"].is_u64());
        assert!(diagnostic["range"]["start"]["character"].is_u64());
        assert!(diagnostic["range"]["end"]["line"].is_u64());
        assert!(diagnostic["range"]["end"]["character"].is_u64());
        assert!(diagnostic["message"].is_string());
    }

    // The full final-document baseline: the pull report and the final
    // publishDiagnostics state must match the committed baseline verbatim
    // (gap plan §7.7).
    let baseline: Value = serde_json::from_str(BASELINE).expect("valid standard LSP baseline");
    assert_eq!(response["resultId"], baseline["resultId"], "result id");
    assert_eq!(
        response["diagnostics"], baseline["diagnostics"],
        "pulled document diagnostics"
    );
    let pushed = &response["publishDiagnostics"];
    let expected_push = &baseline["publishDiagnostics"];
    assert_eq!(
        pushed["uri"], expected_push["uri"],
        "the pushed uri is normalized to file:///<PROJECT>/..."
    );
    assert_eq!(
        pushed["diagnostics"], expected_push["diagnostics"],
        "final publishDiagnostics payload"
    );
}
