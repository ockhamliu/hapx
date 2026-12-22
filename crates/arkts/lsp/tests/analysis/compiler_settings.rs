//! Project compiler settings (`tsconfig.json`) are effective configuration,
//! not decoration.
//!
//! The reproduced gap: HAPX's type stage always ran the strict relation, so a
//! project whose `tsconfig.json` inherits `strictNullChecks: false` still
//! published TS 2322 for `const nullable: string = null`, while ArkTS
//! restrictions (which are a different stage) must keep running. The same
//! fixture also records where the effective value came from and proves that a
//! watched base-file edit refreshes it without restarting the server or losing
//! the selected project and SDK.

use std::path::Path;
use std::sync::Arc;

use arkts_lsp::ServerConfig;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::features::diagnostics::internal_diagnostics;
use arkts_lsp::project::compiler_settings::CompilerSettings;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::Document;
use arkts_lsp_test_support::protocol::{
    await_preload, did_open, initialize_request, initialized, notify, receive_response, request,
    shutdown_session, spawn_server_with_io, uri_of,
};
use arkts_lsp_test_support::sdk_fixture::{PAGE_REL, SdkFixture};
use serde_json::json;

const PAGE_TEXT: &str = "const nullable: string = null;\nconst unsafe: any = 1;\n";

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("fixture directory");
    }
    std::fs::write(path, text).expect("fixture file");
}

fn fixture() -> SdkFixture {
    let base = r#"{ "compilerOptions": { "strictNullChecks": false } }"#;
    SdkFixture::new()
        .project_file(
            "tsconfig.json",
            r#"{ "extends": "./configs/../base.json", "include": ["**/*.ets"] }"#,
        )
        .project_file("base.json", base)
        .project_file(PAGE_REL, PAGE_TEXT)
}

/// The direct host entry uses the same compiler-settings object the server
/// installs. This is the positive/negative pair for the diagnostic filter.
#[test]
fn inherited_strict_null_checks_false_suppresses_the_type_error_but_not_arkts_restrictions() {
    let materialized = fixture().materialize().expect("fixture");
    let root = materialized.project_root.clone();
    let page = root.join(PAGE_REL);
    let uri = arkts_lsp::text::path_to_uri(&page);
    let project = Arc::new(ProjectModel::discover(&root).expect("project discovery"));
    let settings = CompilerSettings::load(&root);
    assert!(!settings.strict_null_checks());
    assert_eq!(settings.source(), "base.json:strictNullChecks");

    let mut host = AnalysisHost::new(project.clone(), Arc::new(SdkModel::empty()))
        .with_compiler_settings(settings);
    host.open(Document::from_path(uri.clone(), &page, 1, PAGE_TEXT));

    let diagnostics = internal_diagnostics(&host.snapshot(), &uri);
    let codes: Vec<_> = diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code.number())
        .collect();
    assert!(
        !codes.contains(&2322),
        "inherited strictNullChecks:false suppresses 2322: {diagnostics:?}"
    );
    assert!(
        codes.contains(&6001),
        "ArkTS restrictions remain independent of strictNullChecks: {diagnostics:?}"
    );

    // Positive control: the same document under the strict default. The host
    // constructor would load the fixture's inherited false value again, so pin
    // the default explicitly.
    let mut strict = AnalysisHost::new(project, Arc::new(SdkModel::empty()))
        .with_compiler_settings(CompilerSettings::default());
    strict.open(Document::from_path(uri.clone(), &page, 1, PAGE_TEXT));
    let strict_codes: Vec<_> = internal_diagnostics(&strict.snapshot(), &uri)
        .into_iter()
        .map(|diagnostic| diagnostic.code.number())
        .collect();
    assert!(
        strict_codes.contains(&2322),
        "the default ArkTS setting keeps the strict-null diagnostic: {strict_codes:?}"
    );
}

fn diagnostic_codes(response: &serde_json::Value) -> Vec<i64> {
    response["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["code"].as_i64())
        .collect()
}

fn pull(client: &lsp_server::Connection, id: i32, uri: &str) -> serde_json::Value {
    client
        .sender
        .send(request(
            id,
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": uri } }),
        ))
        .expect("diagnostic request");
    receive_response(client, id)
        .response_result
        .expect("diagnostic result")
}

fn status(client: &lsp_server::Connection, id: i32) -> serde_json::Value {
    client
        .sender
        .send(request(id, "arkts/workspaceStatus", json!({})))
        .expect("status request");
    receive_response(client, id)
        .response_result
        .expect("status result")
}

#[test]
fn a_watched_tsconfig_base_refreshes_settings_and_preserves_project_and_sdk() {
    let materialized = fixture().materialize().expect("materialize fixture");
    let root = materialized.project_root.clone();
    let base = root.join("base.json");
    let sdk_root = materialized.sdk_root.clone();
    let io = materialized.mem_io();
    let configuration = ServerConfig::new(
        root.clone(),
        sdk_root.clone(),
        materialized.cache_root.clone(),
    );
    let (client, handle) = spawn_server_with_io(configuration, io);

    client
        .sender
        .send(initialize_request(&root))
        .expect("initialize");
    receive_response(&client, 1);
    client.sender.send(initialized()).expect("initialized");
    let _ = await_preload(&client);

    let page = root.join(PAGE_REL);
    let page_uri = arkts_lsp::text::path_to_uri(&page);
    client
        .sender
        .send(did_open(&page_uri, 1, PAGE_TEXT))
        .expect("open page");

    let before = pull(&client, 10, &page_uri);
    assert!(
        !diagnostic_codes(&before).contains(&2322),
        "the inherited false value is effective before the edit: {before}"
    );
    assert!(
        diagnostic_codes(&before).contains(&6001),
        "ArkTS restrictions still report: {before}"
    );
    let before_status = status(&client, 11);
    let before_context = &before_status["contexts"][0];
    assert_eq!(before_context["sdkRoot"], sdk_root.display().to_string());
    assert_eq!(
        before_context["compilerSettings"]["strictNullChecks"],
        false
    );
    assert_eq!(
        before_context["compilerSettings"]["source"],
        "base.json:strictNullChecks"
    );

    // A partial client-settings notification that names only an unrelated
    // editor preference must leave the SDK, project and compiler setting
    // exactly where they were.
    client
        .sender
        .send(notify(
            "workspace/didChangeConfiguration",
            json!({ "settings": { "typescript": { "inlayHints": { "parameterNames": { "enabled": "all" } } } } }),
        ))
        .expect("configuration notification");
    let after_settings = status(&client, 12);
    let settings_context = &after_settings["contexts"][0];
    assert_eq!(settings_context["root"], before_context["root"]);
    assert_eq!(settings_context["sdkRoot"], before_context["sdkRoot"]);
    assert_eq!(
        settings_context["compilerSettings"], before_context["compilerSettings"],
        "an unrelated partial settings update changes no effective compiler setting"
    );
    assert_eq!(settings_context["revision"], before_context["revision"]);

    // The base file is not a project manifest by name; the server recognizes
    // it through the resolved compiler-settings chain and rediscovers.
    write(
        &base,
        r#"{ "compilerOptions": { "strictNullChecks": true } }"#,
    );
    client
        .sender
        .send(notify(
            "workspace/didChangeWatchedFiles",
            json!({ "changes": [{ "uri": uri_of(&base).as_str(), "type": 2 }] }),
        ))
        .expect("watched base change");
    let _ = await_preload(&client);

    let after = pull(&client, 20, &page_uri);
    assert!(
        diagnostic_codes(&after).contains(&2322),
        "the refreshed setting is effective: {after}"
    );
    let after_status = status(&client, 21);
    let context = &after_status["contexts"][0];
    assert_eq!(context["root"], root.display().to_string());
    assert_eq!(
        context["sdkRoot"],
        sdk_root.display().to_string(),
        "the SDK selection is preserved across the settings refresh"
    );
    assert_eq!(context["mode"], "project");
    assert_eq!(context["compilerSettings"]["strictNullChecks"], true);
    assert_eq!(
        context["compilerSettings"]["source"],
        "base.json:strictNullChecks"
    );

    // The open document survives the refresh and still answers navigation.
    client
        .sender
        .send(request(
            30,
            "textDocument/documentSymbol",
            json!({ "textDocument": { "uri": page_uri } }),
        ))
        .expect("symbols");
    let symbols = receive_response(&client, 30)
        .response_result
        .expect("symbols result");
    assert!(
        symbols
            .as_array()
            .is_some_and(|symbols| !symbols.is_empty()),
        "the open document is still served after refresh: {symbols}"
    );

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

// ---------------------------------------------------------------- live refresh

use arkts_lsp_test_support::protocol::initialize_request_with_capabilities;
use arkts_lsp_test_support::sdk_fixture::Materialized;
use lsp_server::{Connection, Message};
use lsp_types::{
    ClientCapabilities, DidChangeWatchedFilesClientCapabilities, WorkspaceClientCapabilities,
};

fn materialize(tsconfig: &str, extra: &[(&str, &str)]) -> Materialized {
    let mut fixture = SdkFixture::new()
        .project_file("tsconfig.json", tsconfig)
        .project_file(PAGE_REL, PAGE_TEXT);
    for (path, text) in extra {
        fixture = fixture.project_file(path, *text);
    }
    fixture.materialize().expect("materialize fixture")
}

fn start(
    materialized: &Materialized,
    capabilities: ClientCapabilities,
) -> (
    Connection,
    std::thread::JoinHandle<anyhow::Result<()>>,
    Vec<Message>,
) {
    let io = materialized.mem_io();
    let configuration = ServerConfig::new(
        materialized.project_root.clone(),
        materialized.sdk_root.clone(),
        materialized.cache_root.clone(),
    );
    let (client, handle) = spawn_server_with_io(configuration, io);
    client
        .sender
        .send(initialize_request_with_capabilities(
            &materialized.project_root,
            capabilities,
        ))
        .expect("initialize");
    receive_response(&client, 1);
    client.sender.send(initialized()).expect("initialized");
    let frames = await_preload(&client);
    let page = materialized.project_root.join(PAGE_REL);
    client
        .sender
        .send(did_open(&arkts_lsp::text::path_to_uri(&page), 1, PAGE_TEXT))
        .expect("open page");
    (client, handle, frames)
}

fn finish(client: Connection, handle: std::thread::JoinHandle<anyhow::Result<()>>) {
    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

fn watched_change(client: &Connection, path: &Path) {
    client
        .sender
        .send(notify(
            "workspace/didChangeWatchedFiles",
            json!({ "changes": [{ "uri": uri_of(path).as_str(), "type": 2 }] }),
        ))
        .expect("watched change");
    let _ = await_preload(client);
}

fn relative_watcher_base(frames: &[Message], watched: &str) -> Option<String> {
    frames.iter().find_map(|message| {
        let Message::Request(request) = message else {
            return None;
        };
        if request.method != "client/registerCapability" {
            return None;
        }
        let params =
            serde_json::from_value::<lsp_types::RegistrationParams>(request.params.clone()).ok()?;
        params.registrations.iter().find_map(|registration| {
            let options = serde_json::from_value::<
                lsp_types::DidChangeWatchedFilesRegistrationOptions,
            >(registration.register_options.clone()?)
            .ok()?;
            options.watchers.iter().find_map(|watcher| {
                let lsp_types::GlobPattern::Relative(relative) = &watcher.glob_pattern else {
                    return None;
                };
                if relative.pattern != watched {
                    return None;
                }
                let lsp_types::OneOf::Right(uri) = &relative.base_uri else {
                    return None;
                };
                Some(uri.as_str().to_owned())
            })
        })
    })
}

fn relative_watch_capabilities() -> ClientCapabilities {
    ClientCapabilities {
        workspace: Some(WorkspaceClientCapabilities {
            did_change_watched_files: Some(DidChangeWatchedFilesClientCapabilities {
                dynamic_registration: Some(true),
                relative_pattern_support: Some(true),
            }),
            ..WorkspaceClientCapabilities::default()
        }),
        ..ClientCapabilities::default()
    }
}

fn page_uri(root: &Path) -> String {
    arkts_lsp::text::path_to_uri(&root.join(PAGE_REL))
}

fn external_relative_is_registered(frames: &[Message], watched: &str) -> bool {
    frames.iter().any(|message| {
        let Message::Request(request) = message else {
            return false;
        };
        if request.method != "client/registerCapability" {
            return false;
        }
        let Ok(params) =
            serde_json::from_value::<lsp_types::RegistrationParams>(request.params.clone())
        else {
            return false;
        };
        params.registrations.iter().any(|registration| {
            let Some(options) = registration.register_options.clone() else {
                return false;
            };
            let Ok(options) = serde_json::from_value::<
                lsp_types::DidChangeWatchedFilesRegistrationOptions,
            >(options) else {
                return false;
            };
            options.watchers.iter().any(|watcher| {
                matches!(
                    &watcher.glob_pattern,
                    lsp_types::GlobPattern::Relative(relative)
                        if relative.pattern == watched
                )
            })
        })
    })
}

#[test]
fn creating_a_missing_inherited_base_refreshes_without_a_restart() {
    let materialized = materialize(r#"{ "extends": "./missing.json" }"#, &[]);
    let root = materialized.project_root.clone();
    let missing = root.join("missing.json");
    let (client, handle, _) = start(&materialized, ClientCapabilities::default());

    let before = pull(&client, 10, &page_uri(&root));
    assert!(diagnostic_codes(&before).contains(&2322), "{before}");
    let before_status = status(&client, 11);
    assert_eq!(
        before_status["contexts"][0]["compilerSettings"]["strictNullChecks"],
        true
    );
    assert!(
        before_status["contexts"][0]["compilerSettings"]["issues"]
            .as_array()
            .is_some_and(|issues| issues.iter().any(|issue| issue
                .as_str()
                .is_some_and(|issue| issue.contains("does not exist")))),
        "{before_status}"
    );

    write(
        &missing,
        r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
    );
    watched_change(&client, &missing);

    let after = pull(&client, 20, &page_uri(&root));
    assert!(!diagnostic_codes(&after).contains(&2322), "{after}");
    let after_status = status(&client, 21);
    assert_eq!(
        after_status["contexts"][0]["compilerSettings"]["strictNullChecks"],
        false
    );
    assert_eq!(
        after_status["contexts"][0]["compilerSettings"]["source"],
        "missing.json:strictNullChecks"
    );
    finish(client, handle);
}

#[test]
fn repairing_a_malformed_inherited_base_refreshes_without_a_restart() {
    let materialized = materialize(
        r#"{ "extends": "./base.json" }"#,
        &[("base.json", "{ this is not json")],
    );
    let root = materialized.project_root.clone();
    let base = root.join("base.json");
    let (client, handle, _) = start(&materialized, ClientCapabilities::default());

    let before_status = status(&client, 10);
    assert_eq!(
        before_status["contexts"][0]["compilerSettings"]["strictNullChecks"],
        true
    );
    assert!(
        before_status["contexts"][0]["compilerSettings"]["issues"]
            .as_array()
            .is_some_and(|issues| issues.iter().any(|issue| issue
                .as_str()
                .is_some_and(|issue| issue.contains("could not be parsed")))),
        "{before_status}"
    );

    write(
        &base,
        r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
    );
    watched_change(&client, &base);

    let after_status = status(&client, 20);
    assert_eq!(
        after_status["contexts"][0]["compilerSettings"]["strictNullChecks"],
        false
    );
    assert_eq!(
        after_status["contexts"][0]["compilerSettings"]["source"],
        "base.json:strictNullChecks"
    );
    finish(client, handle);
}

#[test]
fn a_relative_external_base_refreshes_and_is_registered_relative_to_its_directory() {
    let materialized = materialize(r#"{ "extends": "../shared/base.json" }"#, &[]);
    let root = materialized.project_root.clone();
    let shared = root
        .parent()
        .expect("project parent")
        .join("shared/base.json");
    write(
        &shared,
        r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
    );
    let (client, handle, frames) = start(&materialized, relative_watch_capabilities());
    assert!(
        external_relative_is_registered(&frames, "base.json"),
        "the client is asked to watch the external base: {frames:?}"
    );
    assert_eq!(
        relative_watcher_base(&frames, "base.json").as_deref(),
        Some(arkts_lsp::text::path_to_uri(shared.parent().expect("shared parent")).as_str()),
        "the relative watcher is based at the base directory: {frames:?}"
    );

    let before = pull(&client, 10, &page_uri(&root));
    assert!(!diagnostic_codes(&before).contains(&2322), "{before}");
    let before_status = status(&client, 11);
    assert_eq!(
        before_status["contexts"][0]["compilerSettings"]["source"],
        "../shared/base.json:strictNullChecks"
    );

    write(
        &shared,
        r#"{ "compilerOptions": { "strictNullChecks": true } }"#,
    );
    watched_change(&client, &shared);

    let after = pull(&client, 20, &page_uri(&root));
    assert!(diagnostic_codes(&after).contains(&2322), "{after}");
    assert_eq!(
        status(&client, 21)["contexts"][0]["sdkRoot"],
        materialized.sdk_root.display().to_string()
    );
    finish(client, handle);
}

#[test]
fn an_absolute_external_base_refreshes() {
    let external = tempfile::tempdir().expect("external");
    let base = external.path().join("base.json");
    write(
        &base,
        r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
    );
    let tsconfig = serde_json::json!({ "extends": base.display().to_string() }).to_string();
    let materialized = materialize(&tsconfig, &[]);
    let root = materialized.project_root.clone();
    let (client, handle, _) = start(&materialized, ClientCapabilities::default());

    let before = pull(&client, 10, &page_uri(&root));
    assert!(!diagnostic_codes(&before).contains(&2322), "{before}");
    let before_status = status(&client, 11);
    let source = before_status["contexts"][0]["compilerSettings"]["source"]
        .as_str()
        .expect("source");
    assert!(
        !source.starts_with('/'),
        "status must not leak an absolute path: {source}"
    );

    write(
        &base,
        r#"{ "compilerOptions": { "strictNullChecks": true } }"#,
    );
    watched_change(&client, &base);

    let after = pull(&client, 20, &page_uri(&root));
    assert!(diagnostic_codes(&after).contains(&2322), "{after}");
    finish(client, handle);
}

#[test]
fn editing_a_package_tsconfig_redirect_refreshes() {
    let package = "node_modules/shared/package.json";
    let materialized = materialize(
        r#"{ "extends": "shared" }"#,
        &[
            (package, r#"{ "tsconfig": "configs/base.json" }"#),
            (
                "node_modules/shared/configs/base.json",
                r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
            ),
            (
                "node_modules/shared/configs/strict.json",
                r#"{ "compilerOptions": { "strictNullChecks": true } }"#,
            ),
        ],
    );
    let root = materialized.project_root.clone();
    let package = root.join(package);
    let (client, handle, _) = start(&materialized, ClientCapabilities::default());

    let before = pull(&client, 10, &page_uri(&root));
    assert!(!diagnostic_codes(&before).contains(&2322), "{before}");

    write(&package, r#"{ "tsconfig": "configs/strict.json" }"#);
    watched_change(&client, &package);

    let after = pull(&client, 20, &page_uri(&root));
    assert!(diagnostic_codes(&after).contains(&2322), "{after}");
    assert_eq!(
        status(&client, 21)["contexts"][0]["compilerSettings"]["source"],
        "node_modules/shared/configs/strict.json:strictNullChecks"
    );
    finish(client, handle);
}

#[test]
fn an_explicit_project_outside_the_workspace_registers_and_refreshes_its_root_configs() {
    let materialized = materialize(
        r#"{ "extends": "./base.json" }"#,
        &[(
            "base.json",
            r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
        )],
    );
    let workspace = tempfile::tempdir().expect("client workspace");
    let root = materialized.project_root.clone();
    let io = materialized.mem_io();
    let configuration = ServerConfig::new(
        root.clone(),
        materialized.sdk_root.clone(),
        materialized.cache_root.clone(),
    )
    .with_explicit_projects(vec![root.clone()]);
    let (client, handle) = spawn_server_with_io(configuration, io);
    client
        .sender
        .send(initialize_request_with_capabilities(
            workspace.path(),
            relative_watch_capabilities(),
        ))
        .expect("initialize");
    receive_response(&client, 1);
    client.sender.send(initialized()).expect("initialized");
    let frames = await_preload(&client);
    let page = page_uri(&root);
    client
        .sender
        .send(did_open(&page, 1, PAGE_TEXT))
        .expect("open page");

    assert_eq!(
        status(&client, 10)["contexts"][0]["root"],
        root.display().to_string(),
        "the explicit project is attached outside the client workspace"
    );
    assert!(
        external_relative_is_registered(&frames, "tsconfig.json"),
        "the project root tsconfig needs a relative watcher: {frames:?}"
    );
    assert!(
        external_relative_is_registered(&frames, "base.json"),
        "the inherited base needs a relative watcher: {frames:?}"
    );
    assert_eq!(
        relative_watcher_base(&frames, "base.json").as_deref(),
        Some(arkts_lsp::text::path_to_uri(&root).as_str()),
        "the explicit project's base is watched from its own directory: {frames:?}"
    );

    let before = pull(&client, 11, &page);
    assert!(!diagnostic_codes(&before).contains(&2322), "{before}");
    let base = root.join("base.json");
    write(
        &base,
        r#"{ "compilerOptions": { "strictNullChecks": true } }"#,
    );
    watched_change(&client, &base);
    let after = pull(&client, 20, &page);
    assert!(diagnostic_codes(&after).contains(&2322), "{after}");
    finish(client, handle);
}

#[test]
fn an_external_base_without_relative_pattern_support_refreshes_only_on_a_reported_event() {
    let materialized = materialize(r#"{ "extends": "../shared/base.json" }"#, &[]);
    let root = materialized.project_root.clone();
    let shared = root
        .parent()
        .expect("project parent")
        .join("shared/base.json");
    write(
        &shared,
        r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
    );
    let (client, handle, frames) = start(&materialized, ClientCapabilities::default());
    assert!(
        !frames.iter().any(|message| matches!(
            message,
            Message::Request(request) if request.method == "client/registerCapability"
        )),
        "a client without dynamic registration is sent no watcher request"
    );

    let before = pull(&client, 10, &page_uri(&root));
    assert!(!diagnostic_codes(&before).contains(&2322), "{before}");
    write(
        &shared,
        r#"{ "compilerOptions": { "strictNullChecks": true } }"#,
    );
    watched_change(&client, &shared);
    let after = pull(&client, 20, &page_uri(&root));
    assert!(diagnostic_codes(&after).contains(&2322), "{after}");
    finish(client, handle);
}

#[test]
fn an_external_base_introduced_after_registration_refreshes_on_its_event() {
    let materialized = materialize(
        r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
        &[],
    );
    let root = materialized.project_root.clone();
    let tsconfig = root.join("tsconfig.json");
    let shared = root
        .parent()
        .expect("project parent")
        .join("shared/base.json");
    let (client, handle, frames) = start(&materialized, relative_watch_capabilities());
    assert!(
        !external_relative_is_registered(&frames, "base.json"),
        "the base did not exist when the registration was sent: {frames:?}"
    );

    write(&tsconfig, r#"{ "extends": "../shared/base.json" }"#);
    watched_change(&client, &tsconfig);
    let after_tsconfig = status(&client, 10);
    assert_eq!(
        after_tsconfig["contexts"][0]["compilerSettings"]["strictNullChecks"], true,
        "the newly referenced external base is missing at first"
    );

    write(
        &shared,
        r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
    );
    watched_change(&client, &shared);
    let after_base = status(&client, 20);
    assert_eq!(
        after_base["contexts"][0]["compilerSettings"]["strictNullChecks"],
        false
    );
    assert_eq!(
        after_base["contexts"][0]["compilerSettings"]["source"],
        "../shared/base.json:strictNullChecks"
    );
    finish(client, handle);
}

#[test]
fn an_external_base_with_a_missing_parent_refreshes_when_the_parent_and_file_arrive() {
    let materialized = materialize(r#"{ "extends": "../not-yet/base.json" }"#, &[]);
    let root = materialized.project_root.clone();
    let parent = root.parent().expect("project parent").join("not-yet");
    let base = parent.join("base.json");
    let (client, handle, frames) = start(&materialized, relative_watch_capabilities());
    assert!(
        !external_relative_is_registered(&frames, "base.json"),
        "there is no existing parent directory to base a relative watcher on: {frames:?}"
    );

    let before = status(&client, 10);
    assert_eq!(
        before["contexts"][0]["compilerSettings"]["strictNullChecks"],
        true
    );
    std::fs::create_dir_all(&parent).expect("external parent");
    write(
        &base,
        r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
    );
    watched_change(&client, &base);
    let after = status(&client, 20);
    assert_eq!(
        after["contexts"][0]["compilerSettings"]["strictNullChecks"],
        false
    );
    finish(client, handle);
}

#[test]
fn a_package_installed_at_a_higher_workspace_ancestor_refreshes_on_creation() {
    let materialized = materialize(r#"{ "extends": "shared" }"#, &[]);
    let root = materialized.project_root.clone();
    let package = root
        .parent()
        .expect("project parent")
        .join("node_modules/shared");
    let (client, handle, _) = start(&materialized, ClientCapabilities::default());

    let before = status(&client, 10);
    assert_eq!(
        before["contexts"][0]["compilerSettings"]["strictNullChecks"],
        true
    );

    write(
        &package.join("package.json"),
        r#"{ "tsconfig": "tsconfig.build.json" }"#,
    );
    write(
        &package.join("tsconfig.build.json"),
        r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
    );
    watched_change(&client, &package.join("package.json"));

    let after = status(&client, 20);
    assert_eq!(
        after["contexts"][0]["compilerSettings"]["strictNullChecks"],
        false
    );
    assert_eq!(
        after["contexts"][0]["compilerSettings"]["source"],
        "../node_modules/shared/tsconfig.build.json:strictNullChecks"
    );
    finish(client, handle);
}

#[test]
fn an_escaped_package_tsconfig_is_never_an_external_watcher_path() {
    let materialized = materialize(
        r#"{ "extends": "shared" }"#,
        &[(
            "node_modules/shared/package.json",
            r#"{ "tsconfig": "../../../outside.json" }"#,
        )],
    );
    let root = materialized.project_root.clone();
    let outside = root.parent().expect("project parent").join("outside.json");
    write(
        &outside,
        r#"{ "compilerOptions": { "strictNullChecks": false } }"#,
    );
    let (client, handle, frames) = start(&materialized, relative_watch_capabilities());
    assert!(
        !external_relative_is_registered(&frames, "outside.json"),
        "an escaped package redirect must not create a watcher: {frames:?}"
    );
    let status = status(&client, 10);
    assert_eq!(
        status["contexts"][0]["compilerSettings"]["strictNullChecks"],
        true
    );
    assert!(
        status["contexts"][0]["compilerSettings"]["issues"]
            .as_array()
            .is_some_and(|issues| issues.iter().any(|issue| issue
                .as_str()
                .is_some_and(|issue| issue.contains("escapes the package root")))),
        "{status}"
    );
    finish(client, handle);
}
