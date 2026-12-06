// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Process-level API-applicability acceptance for the shared multi-project
//! session.
//!
//! Two projects over **one** SDK tree and **one** native LSP process carry the
//! same source text but different effective configurations:
//!
//! | | project A | project B |
//! | --- | --- | --- |
//! | compile SDK | `5.0.0(12)` | `5.0.0(10)` |
//! | compatible SDK | `5.0.0(10)` | `5.0.0(9)` |
//! | bundle type | `app` | `atomicService` |
//! | device types | `phone`, `tablet` | `watch` |
//!
//! The SDK declarations use the real `@since` / `@atomicservice` / `@syscap`
//! annotations and the SDK ships the real `api/device-define/*.json` shape, so
//! the differences are computed by the production applicability layer rather
//! than by a fixture that only renames a cache key.
//!
//! The suite pins that completion, `completionItem/resolve`, hover, signature
//! help and the 8001–8004 call-site diagnostics distinguish the two contexts;
//! that `hapx check` reports the same diagnostics as the LSP for the same
//! project (they share the check pipeline); and that the shared session's
//! answers equal the two single-project standalone baselines after
//! normalization.
//!
//! Everything is hermetic: temporary projects and SDK, the fake toolchain (no
//! Node, no ace-server) and an isolated HOME for `hapx check`. No editor GUI
//! or device was run.

#[path = "support/native.rs"]
pub mod native;

use native::*;

use std::path::{Path, PathBuf};
use std::process::Command;

use arkts_lsp_test_support::coords::{offset_of, offset_of_any, position_at};
use arkts_lsp_test_support::sdk_fixture::{
    ProductVariant, SdkFixture, build_profile_with_products, module_manifest_with_devices,
};
use serde_json::{Value, json};

const PAGE_REL: &str = "entry/src/main/ets/pages/Index.ets";
const COMPLETE_REL: &str = "entry/src/main/ets/pages/Complete.ets";
const SIGNATURE_REL: &str = "entry/src/main/ets/pages/Signature.ets";

const SDK_PKG: &str =
    r#"{"meta":{"version":"1.0.0"},"data":{"apiVersion":"12","platformVersion":"5.0.0"}}"#;

/// Declarations with the real vendor annotation shapes. Each entry exercises
/// one applicability dimension.
const SDK_DTS: &str = "\
/**
 * @since 9
 * @syscap SystemCapability.Core
 */
export declare function core9(): void;
/**
 * @since 11
 * @syscap SystemCapability.Core
 */
export declare function core11(): void;
/**
 * @since 10
 * @syscap SystemCapability.Core
 */
export declare function core10(): void;
/**
 * @since 9
 * @atomicservice [since 11]
 * @syscap SystemCapability.Core
 */
export declare function atomic11(): void;
/**
 * @since 11
 * @syscap SystemCapability.Core
 */
export declare function gated(value: number): void;
/**
 * @since 9
 * @syscap SystemCapability.PhoneOnly
 */
export declare function corePhone(): void;
/**
 * @since 11
 * @syscap SystemCapability.Core
 */
export declare function overloaded(value: number): void;
/**
 * @since 9
 * @syscap SystemCapability.Core
 */
export declare function overloaded(value: string): void;
";

const PHONE_DEVICE: &str = r#"{"SysCaps":["SystemCapability.Core","SystemCapability.PhoneOnly"]}"#;
const TABLET_DEVICE: &str = r#"{"SysCaps":["SystemCapability.Core"]}"#;
const WATCH_DEVICE: &str = r#"{"SysCaps":["SystemCapability.Core"]}"#;

/// The use-site page shared by both projects. Positions are resolved from this
/// text, never from hard-coded line numbers.
const INDEX_SOURCE: &str = "\
import { core9, core11, core10, atomic11, corePhone } from '@ohos.fixture';

export function callSites(): void {
  core9();
  core11();
  core10();
  atomic11();
  corePhone();
}
";

/// The completion page. `core` is an unresolved import on purpose: completion
/// inside the import clause lists the SDK's exports, which is the surface
/// annotates; the unresolved binding itself is not part of the diagnostic
/// parity comparison.
const COMPLETE_SOURCE: &str = "\
import { core } from '@ohos.fixture';

export const probe = 1;
";

/// The signature page: one non-overloaded SDK function, so the facade's
/// signature and the declaration align one-to-one and the applicability note
/// belongs to the only signature the client sees.
const SIGNATURE_SOURCE: &str = "\
import { gated } from '@ohos.fixture';
gated(1);
";

fn dir_uri(path: &Path) -> String {
    url::Url::from_directory_path(arkts_lsp::text::normalize_path_spelling(
        path.canonicalize().unwrap(),
    ))
    .expect("a directory URI")
    .to_string()
}

fn same_path(text: &str, path: &Path) -> bool {
    let expected = arkts_lsp::text::normalize_path_spelling(
        path.canonicalize().unwrap_or_else(|_| path.to_path_buf()),
    );
    let actual = arkts_lsp::text::normalize_path_spelling(PathBuf::from(text));
    actual == expected
}

fn status(process: &mut NativeProcess, id: i32) -> Value {
    request(process, id, "arkts/workspaceStatus", json!({}))
}

fn project_contexts(status: &Value) -> Vec<Value> {
    status["contexts"]
        .as_array()
        .expect("contexts")
        .iter()
        .filter(|context| context["mode"] == "project")
        .cloned()
        .collect()
}

fn wait_ready(process: &mut NativeProcess, mut id: i32, expected: usize) -> (Value, i32) {
    for _ in 0..400 {
        let current = status(process, id);
        id += 1;
        let contexts = project_contexts(&current);
        if contexts.len() == expected && contexts.iter().all(|context| context["state"] == "ready")
        {
            return (current, id);
        }
    }
    panic!(
        "the session never reported {expected} ready project contexts; stderr so far:\n{}",
        process.stderr_text()
    );
}

fn initialize(process: &mut NativeProcess, workspace_root: &Path) {
    let response = process.initialize(json!({
        "processId": null,
        "rootUri": null,
        "workspaceFolders": [{ "uri": dir_uri(workspace_root), "name": "ws" }],
        "capabilities": {},
    }));
    assert!(
        response.response_result.is_ok(),
        "the workspace initializes: {response:?}"
    );
    process.initialized();
}

fn write_sdk(workspace: &NativeWorkspace) {
    SdkFixture::new()
        .sdk_file("sdk-pkg.json", SDK_PKG)
        .declaration("@ohos.fixture", SDK_DTS)
        .sdk_file("openharmony/ets/api/device-define/phone.json", PHONE_DEVICE)
        .sdk_file(
            "openharmony/ets/api/device-define/tablet.json",
            TABLET_DEVICE,
        )
        .sdk_file("openharmony/ets/api/device-define/watch.json", WATCH_DEVICE)
        .materialize_sdk_at(&workspace.sdk_root())
        .expect("the shared SDK materializes");
}

/// Write one project variant: the product declaration, the device set and the
/// two source pages.
fn write_project_variant(root: &Path, product: ProductVariant<'_>, devices: &[&str]) {
    write_project(root);
    std::fs::write(
        root.join("build-profile.json5"),
        build_profile_with_products(&[product]),
    )
    .unwrap();
    let main = root.join("entry/src/main");
    std::fs::create_dir_all(main.join("ets/pages")).unwrap();
    std::fs::write(
        main.join("module.json5"),
        module_manifest_with_devices("entry", devices),
    )
    .unwrap();
    std::fs::write(main.join("ets/pages/Index.ets"), INDEX_SOURCE).unwrap();
    std::fs::write(main.join("ets/pages/Complete.ets"), COMPLETE_SOURCE).unwrap();
    std::fs::write(main.join("ets/pages/Signature.ets"), SIGNATURE_SOURCE).unwrap();
}

struct Fixture {
    workspace: NativeWorkspace,
    root: PathBuf,
    a: PathBuf,
    b: PathBuf,
    /// The isolated HOME `hapx check` reads.
    home: PathBuf,
}

fn fixture() -> Fixture {
    let workspace = NativeWorkspace::new();
    let root = workspace.parent.join("applicability-workspace");
    std::fs::create_dir_all(&root).unwrap();
    write_sdk(&workspace);
    let a = root.join("app-a");
    let b = root.join("app-b");
    let a_product = {
        let mut product = ProductVariant::new("default");
        product.compile_sdk = Some("5.0.0(12)");
        product.compatible_sdk = Some("5.0.0(10)");
        product.target_sdk = Some("5.0.0(11)");
        product.bundle_type = Some("app");
        product.compatibility = Some("warn");
        product.runtime_os = Some("HarmonyOS");
        product
    };
    let b_product = {
        let mut product = ProductVariant::new("default");
        product.compile_sdk = Some("5.0.0(10)");
        product.compatible_sdk = Some("5.0.0(9)");
        product.target_sdk = Some("5.0.0(9)");
        product.bundle_type = Some("atomicService");
        product.compatibility = Some("warn");
        product.runtime_os = Some("HarmonyOS");
        product
    };
    write_project_variant(&a, a_product, &["phone", "tablet"]);
    write_project_variant(&b, b_product, &["watch"]);
    std::fs::write(
        a.join("AppScope/app.json5"),
        "{ app: { bundleName: 'com.example.app-a' } }",
    )
    .unwrap();
    std::fs::write(
        b.join("AppScope/app.json5"),
        "{ app: { bundleName: 'com.example.app-b' } }",
    )
    .unwrap();
    let home = workspace.parent.join("home");
    std::fs::create_dir_all(&home).unwrap();
    Fixture {
        workspace,
        root,
        a,
        b,
        home,
    }
}

fn open_pages(process: &mut NativeProcess, root: &Path) {
    for (page, source) in [
        (PAGE_REL, INDEX_SOURCE),
        (COMPLETE_REL, COMPLETE_SOURCE),
        (SIGNATURE_REL, SIGNATURE_SOURCE),
    ] {
        process.did_open(&uri_in(root, page), source);
    }
}

/// The shared session: one process, two projects, both pages open.
fn shared_session(fixture: &Fixture) -> (NativeProcess, i32) {
    let mut process = start_hapx(
        &fixture.root,
        &fixture.workspace.data_dir,
        &fixture.workspace.cache_dir,
        &fixture.workspace.state_dir,
        &["--experimental"],
        &[],
    );
    initialize(&mut process, &fixture.root);
    let (loaded, id) = wait_ready(&mut process, 2, 2);
    assert_eq!(project_contexts(&loaded).len(), 2, "{loaded}");
    open_pages(&mut process, &fixture.a);
    open_pages(&mut process, &fixture.b);
    (process, id)
}

/// A single-project session over the same on-disk project, for the baseline.
fn standalone_session(fixture: &Fixture, project: &Path) -> (NativeProcess, i32) {
    let mut process = start_hapx(
        project,
        &fixture.workspace.data_dir,
        &fixture.workspace.cache_dir,
        &fixture.workspace.state_dir,
        &["--experimental"],
        &[],
    );
    initialize(&mut process, project);
    let (loaded, mut id) = wait_ready(&mut process, 2, 1);
    open_pages(&mut process, project);
    // One more status proves the overlay-bearing session is still ready before
    // a test asks for answers.
    let (_, next) = wait_ready(&mut process, id, 1);
    id = next;
    assert_eq!(project_contexts(&loaded).len(), 1, "{loaded}");
    (process, id)
}

fn completion_at(
    process: &mut NativeProcess,
    id: i32,
    uri: &str,
    source: &str,
    needle: &str,
) -> Value {
    let position = position_at(source, offset_of(source, needle, 0) + needle.len());
    request(
        process,
        id,
        "textDocument/completion",
        json!({
            "textDocument": { "uri": uri },
            "position": position,
            "context": { "triggerKind": 1 },
        }),
    )
}

fn hover_at(
    process: &mut NativeProcess,
    id: i32,
    uri: &str,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> String {
    let position = position_at(source, offset_of(source, needle, occurrence));
    let result = request(
        process,
        id,
        "textDocument/hover",
        json!({
            "textDocument": { "uri": uri },
            "position": position,
        }),
    );
    if result.is_null() {
        String::new()
    } else {
        hover_markdown(&result)
    }
}

fn signature_docs(process: &mut NativeProcess, id: i32, uri: &str, source: &str) -> Vec<String> {
    let position = position_at(source, offset_of_any(source, "gated(", 0) + "gated(".len());
    let result = request(
        process,
        id,
        "textDocument/signatureHelp",
        json!({
            "textDocument": { "uri": uri },
            "position": position,
            "context": { "triggerKind": 1, "isRetrigger": false },
        }),
    );
    let signatures = result["signatures"].as_array().cloned().unwrap_or_default();
    let mut docs: Vec<String> = signatures
        .iter()
        .map(|signature| match &signature["documentation"] {
            Value::String(text) => text.clone(),
            Value::Object(object) => object
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            _ => String::new(),
        })
        .collect();
    docs.sort();
    docs
}

/// Item lookup ignores `data`, which carries fixture paths a baseline session
/// also carries, and `label`, which renders the declaration signature. The
/// stable identity is `filterText`, falling back to the label for clients that
/// omit it.
fn completion_item(completion: &Value, label: &str) -> Option<Value> {
    let (items, _) = completion_items(completion);
    items.into_iter().find(|item| {
        item["filterText"]
            .as_str()
            .or_else(|| item["label"].as_str())
            == Some(label)
    })
}

fn resolved_detail(process: &mut NativeProcess, id: i32, item: &Value) -> String {
    let resolved = request(process, id, "completionItem/resolve", item.clone());
    let detail = resolved["detail"].as_str().unwrap_or_default().to_owned();
    let documentation = match &resolved["documentation"] {
        Value::String(text) => text.clone(),
        Value::Object(object) => object
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        _ => String::new(),
    };
    format!("{detail}\n{documentation}")
}

/// The normalized completion answer (label/detail/kind, sorted).
fn normalize_completion(completion: &Value) -> Value {
    let (items, incomplete) = completion_items(completion);
    let mut items: Vec<Value> = items
        .iter()
        .map(|item| {
            json!({
                "label": item["label"],
                "detail": item["detail"],
                "kind": item["kind"],
            })
        })
        .collect();
    items.sort_by(|left, right| {
        left["label"]
            .as_str()
            .unwrap_or_default()
            .cmp(right["label"].as_str().unwrap_or_default())
    });
    json!({ "isIncomplete": incomplete, "items": items })
}

/// The normalized pull diagnostics of one page (code/severity/position/message,
/// sorted).
fn normalize_diagnostics(mut items: Vec<Value>) -> Vec<Value> {
    let mut normalized: Vec<Value> = items
        .drain(..)
        .map(|item| {
            json!({
                "code": item["code"],
                "severity": item["severity"],
                "line": item["range"]["start"]["line"],
                "character": item["range"]["start"]["character"],
                "message": item["message"],
            })
        })
        .collect();
    normalized.sort_by(|left, right| {
        (
            left["line"].as_u64(),
            left["character"].as_u64(),
            left["code"].as_i64(),
        )
            .cmp(&(
                right["line"].as_u64(),
                right["character"].as_u64(),
                right["code"].as_i64(),
            ))
    });
    normalized
}

fn diagnostics_codes(items: &[Value]) -> Vec<i64> {
    items
        .iter()
        .filter_map(|item| item["code"].as_i64())
        .collect()
}

fn diagnostic_at(items: &[Value], needle: &str) -> Vec<Value> {
    let offset = offset_of(INDEX_SOURCE, needle, 1);
    let position = position_at(INDEX_SOURCE, offset);
    items
        .iter()
        .filter(|item| {
            item["line"] == json!(position.line) && item["character"] == json!(position.character)
        })
        .cloned()
        .collect()
}

fn run_check(fixture: &Fixture, project: &Path) -> Value {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hapx"));
    command
        .args(["check", "--json", "--sdk-root"])
        .arg(fixture.workspace.sdk_root())
        .current_dir(project)
        .env("HOME", &fixture.home)
        .env_remove("HAPX_HOME")
        .env_remove("HAPX_DATA_DIR")
        .env_remove("HAPX_CACHE_DIR")
        .env_remove("HAPX_STATE_DIR")
        .env_remove("HAPX_RUNTIME_DIR")
        .env_remove("HAPX_TOOLCHAIN")
        .env_remove("HAPX_DEVECO_ROOT")
        .env_remove("HAPX_CONFIG_DIR")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CACHE_HOME")
        .env_remove("XDG_STATE_HOME");
    let output = command.output().expect("hapx check runs");
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "hapx check did not print a JSON document: {error}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

/// Pull diagnostics for `page` and drain the interleaved refresh requests.
fn page_diagnostics(process: &mut NativeProcess, id: i32, root: &Path, page: &str) -> Vec<Value> {
    pull_diagnostics(process, id, &uri_in(root, page))
}

#[test]
fn completion_and_resolve_differ_by_compatible_sdk() {
    let fixture = fixture();
    let (mut process, mut id) = shared_session(&fixture);
    let a_completion = completion_at(
        &mut process,
        id,
        &uri_in(&fixture.a, COMPLETE_REL),
        COMPLETE_SOURCE,
        "core",
    );
    id += 1;
    let b_completion = completion_at(
        &mut process,
        id,
        &uri_in(&fixture.b, COMPLETE_REL),
        COMPLETE_SOURCE,
        "core",
    );
    id += 1;

    let a_core11 = completion_item(&a_completion, "core11").unwrap_or_else(|| {
        panic!("A (compatible 10) keeps the since-11 API as a conditional candidate")
    });
    let a_detail = a_core11["detail"].as_str().unwrap_or_default();
    assert!(
        a_detail.contains("requires API 11"),
        "A's candidate says what it requires: {a_detail}"
    );
    assert!(
        completion_item(&b_completion, "core11").is_none(),
        "B (compile 10) excludes an API its SDK does not have: {}",
        labels(&completion_items(&b_completion).0).join(", ")
    );

    // The same since-10 API is available in A (compatible 10) and conditional
    // in B (compatible 9), so `completionItem/resolve` for one label must
    // re-derive two different answers.
    // The same label resolves to different context facts: A's phone+tablet set
    // makes `corePhone` conditional (one device lacks the SysCap), while B's
    // atomic context cannot decide compatibility/device facts before the
    // atomic rule epoch and therefore keeps the item without inventing a note.
    let a_phone = completion_item(&a_completion, "corePhone").expect("A offers corePhone");
    let b_phone = completion_item(&b_completion, "corePhone").expect("B keeps unknown candidates");
    let a_resolved_phone = resolved_detail(&mut process, id, &a_phone);
    id += 1;
    let b_resolved_phone = resolved_detail(&mut process, id, &b_phone);
    id += 1;
    assert!(
        a_resolved_phone.contains("tablet") && a_resolved_phone.contains("unsupported"),
        "A's resolve re-derives the device requirement: {a_resolved_phone}"
    );
    assert!(
        !b_resolved_phone.contains("unsupported"),
        "B's atomic context does not invent a device verdict: {b_resolved_phone}"
    );
    let a_resolved_core11 = resolved_detail(&mut process, id, &a_core11);
    id += 1;
    assert!(
        a_resolved_core11.contains("requires API 11"),
        "resolving A's core11 keeps the current context's requirement: {a_resolved_core11}"
    );
    assert_ne!(
        normalize_completion(&a_completion),
        normalize_completion(&b_completion),
        "the two contexts' completion answers must not be interchangeable"
    );
    process.shutdown_and_exit(id);
}

#[test]
fn atomic_service_and_device_sets_change_call_site_diagnostics() {
    let fixture = fixture();
    let (mut process, mut id) = shared_session(&fixture);
    let contexts = status(&mut process, id);
    id += 1;
    let contexts = project_contexts(&contexts);
    let a_context = contexts
        .iter()
        .find(|context| {
            context["root"]
                .as_str()
                .is_some_and(|text| same_path(text, &fixture.a))
        })
        .expect("context A");
    let b_context = contexts
        .iter()
        .find(|context| {
            context["root"]
                .as_str()
                .is_some_and(|text| same_path(text, &fixture.b))
        })
        .expect("context B");
    assert_eq!(
        a_context["sdkRoot"], b_context["sdkRoot"],
        "both contexts share one installed SDK model"
    );
    assert_ne!(
        a_context["configurationGeneration"], b_context["configurationGeneration"],
        "different compile/compatible/bundle/device facts are different context keys: {contexts:?}"
    );
    assert!(
        a_context["revision"].is_number() && b_context["revision"].is_number(),
        "each context publishes its own revision number: {contexts:?}"
    );
    let a_diagnostics =
        normalize_diagnostics(page_diagnostics(&mut process, id, &fixture.a, PAGE_REL));
    id += 1;
    let b_diagnostics =
        normalize_diagnostics(page_diagnostics(&mut process, id, &fixture.b, PAGE_REL));
    id += 1;

    let a_codes = diagnostics_codes(&a_diagnostics);
    let b_codes = diagnostics_codes(&b_diagnostics);
    assert!(
        !a_codes.contains(&8001) && !a_codes.contains(&8004),
        "A's compile SDK 12 contains API 11 and it is a normal app, so neither the compile nor the atomic-service gate excludes anything: {a_diagnostics:?}"
    );
    assert!(
        a_codes.contains(&8002),
        "A's compatible SDK 10 reports the since-11 API as a compatibility risk: {a_diagnostics:?}"
    );
    assert!(
        a_codes.contains(&8003),
        "A's phone+tablet set supports the PhoneOnly API only partially: {a_diagnostics:?}"
    );
    assert!(
        b_codes.contains(&8001),
        "B's compile SDK 10 excludes the since-11 API: {b_diagnostics:?}"
    );
    assert!(
        b_codes.contains(&8004),
        "B's atomic service starts at API 11 but its compile/compatible levels are lower: {b_diagnostics:?}"
    );
    assert!(
        !b_codes.contains(&8002) && !b_codes.contains(&8003),
        "B's compatible API 9 is below the atomic-rule epoch 11, so the atomic rule is undecidable and the layer stays silent on compatibility/device instead of inventing a verdict: {b_diagnostics:?}"
    );
    let all: std::collections::BTreeSet<i64> = a_codes.iter().chain(&b_codes).copied().collect();
    assert_eq!(
        all,
        [8001, 8002, 8003, 8004].into_iter().collect(),
        "the two contexts together cover every applicability rule: A {a_diagnostics:?}, B {b_diagnostics:?}"
    );
    assert_ne!(
        a_diagnostics, b_diagnostics,
        "the same source position must not get one interchangeable report"
    );
    // The anchor is the API identifier the developer must change.
    let core11 = diagnostic_at(&b_diagnostics, "core11");
    assert_eq!(
        core11.len(),
        1,
        "one 8001 diagnostic on core11: {b_diagnostics:?}"
    );
    assert_eq!(core11[0]["code"], json!(8001));
    assert_eq!(core11[0]["severity"], json!(1));
    process.shutdown_and_exit(id);
}

#[test]
fn hover_and_signature_help_explain_unavailable_apis() {
    let fixture = fixture();
    let (mut process, mut id) = shared_session(&fixture);
    let a_hover = hover_at(
        &mut process,
        id,
        &uri_in(&fixture.a, PAGE_REL),
        INDEX_SOURCE,
        "core11",
        1,
    );
    id += 1;
    let b_hover = hover_at(
        &mut process,
        id,
        &uri_in(&fixture.b, PAGE_REL),
        INDEX_SOURCE,
        "core11",
        1,
    );
    id += 1;
    assert!(
        a_hover.contains("**API applicability**: conditional")
            && a_hover.contains("starts at API 11"),
        "A's hover explains the conditional requirement: {a_hover}"
    );
    assert!(
        b_hover.contains("**API applicability**: not available"),
        "B's hover explains the compile exclusion: {b_hover}"
    );
    assert_ne!(
        a_hover, b_hover,
        "the two contexts explain different answers"
    );

    let a_signature = signature_docs(
        &mut process,
        id,
        &uri_in(&fixture.a, SIGNATURE_REL),
        SIGNATURE_SOURCE,
    );
    id += 1;
    let b_signature = signature_docs(
        &mut process,
        id,
        &uri_in(&fixture.b, SIGNATURE_REL),
        SIGNATURE_SOURCE,
    );
    id += 1;
    assert!(
        a_signature
            .iter()
            .any(|doc| doc.contains("Conditionally available") && doc.contains("API 11")),
        "A marks the since-11 signature conditional: {a_signature:?}"
    );
    assert!(
        b_signature
            .iter()
            .any(|doc| doc.contains("Not available in the current project")),
        "B marks the same overload unavailable: {b_signature:?}"
    );
    assert_ne!(a_signature, b_signature);
    process.shutdown_and_exit(id);
}

#[test]
fn lsp_diagnostics_match_hapx_check_on_the_same_project() {
    let fixture = fixture();
    let (mut process, mut id) = shared_session(&fixture);
    let lsp = normalize_diagnostics(page_diagnostics(&mut process, id, &fixture.b, PAGE_REL));
    id += 1;
    let document = run_check(&fixture, &fixture.b);
    assert_eq!(
        document["completeness"]["complete"], true,
        "the hermetic check completed: {document}"
    );
    let relative = PAGE_REL;
    let mut check: Vec<Value> = document["diagnostics"]
        .as_array()
        .expect("check diagnostics")
        .iter()
        .filter(|diagnostic| diagnostic["path"] == json!(relative))
        .map(|diagnostic| {
            let severity = match diagnostic["severity"].as_str() {
                Some("error") => 1,
                Some("warning") => 2,
                Some("information") => 3,
                Some("hint") => 4,
                other => panic!("unknown check severity {other:?}: {diagnostic}"),
            };
            json!({
                "code": diagnostic["code"],
                "severity": severity,
                "line": diagnostic["line"].as_u64().unwrap_or(1) - 1,
                "character": diagnostic["column"].as_u64().unwrap_or(1) - 1,
                "message": diagnostic["message"],
            })
        })
        .collect();
    check.sort_by(|left, right| {
        (
            left["line"].as_u64(),
            left["character"].as_u64(),
            left["code"].as_i64(),
        )
            .cmp(&(
                right["line"].as_u64(),
                right["character"].as_u64(),
                right["code"].as_i64(),
            ))
    });
    assert_eq!(
        lsp, check,
        "the LSP pull report and `hapx check` must agree for the same project"
    );
    let codes = diagnostics_codes(&lsp);
    assert!(
        codes.contains(&8001) && codes.contains(&8004),
        "the shared pipeline reports B's compile and atomic-service exclusions: {lsp:?}"
    );
    assert_eq!(
        codes.iter().filter(|code| **code == 8001).count(),
        2,
        "the compile exclusion is anchored on both the import binding and the callee: {lsp:?}"
    );
    process.shutdown_and_exit(id);
}

#[test]
fn a_shared_session_matches_the_two_standalone_baseline() {
    let fixture = fixture();
    // The shared session first, then one fresh process per project. Each
    // process reads the same project tree, the same SDK and the same source.
    let (mut shared, mut id) = shared_session(&fixture);
    let mut shared_answers = Vec::new();
    for project in [&fixture.a, &fixture.b] {
        let completion = completion_at(
            &mut shared,
            id,
            &uri_in(project, COMPLETE_REL),
            COMPLETE_SOURCE,
            "core",
        );
        id += 1;
        let hover = hover_at(
            &mut shared,
            id,
            &uri_in(project, PAGE_REL),
            INDEX_SOURCE,
            "core11",
            1,
        );
        id += 1;
        let signature = signature_docs(
            &mut shared,
            id,
            &uri_in(project, SIGNATURE_REL),
            SIGNATURE_SOURCE,
        );
        id += 1;
        let diagnostics =
            normalize_diagnostics(page_diagnostics(&mut shared, id, project, PAGE_REL));
        id += 1;
        shared_answers.push(json!({
            "completion": normalize_completion(&completion),
            "hover": hover,
            "signature": signature,
            "diagnostics": diagnostics,
        }));
    }
    shared.shutdown_and_exit(id);

    for (index, project) in [&fixture.a, &fixture.b].into_iter().enumerate() {
        let (mut standalone, mut id) = standalone_session(&fixture, project);
        let completion = completion_at(
            &mut standalone,
            id,
            &uri_in(project, COMPLETE_REL),
            COMPLETE_SOURCE,
            "core",
        );
        id += 1;
        let hover = hover_at(
            &mut standalone,
            id,
            &uri_in(project, PAGE_REL),
            INDEX_SOURCE,
            "core11",
            1,
        );
        id += 1;
        let signature = signature_docs(
            &mut standalone,
            id,
            &uri_in(project, SIGNATURE_REL),
            SIGNATURE_SOURCE,
        );
        id += 1;
        let diagnostics =
            normalize_diagnostics(page_diagnostics(&mut standalone, id, project, PAGE_REL));
        id += 1;
        let baseline = json!({
            "completion": normalize_completion(&completion),
            "hover": hover,
            "signature": signature,
            "diagnostics": diagnostics,
        });
        assert_eq!(
            shared_answers[index],
            baseline,
            "the shared session must answer project {} exactly like its standalone baseline",
            project.display()
        );
        standalone.shutdown_and_exit(id);
    }
}
