// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Client `initialize` rewriting and capability merging.
//!
//! Initialization is atomic: discovery, toolchain resolution, backend
//! startup, and every backend initialize response must all succeed or the
//! broker responds with a framed error and shuts every started child down.
//!
//! Every backend receives an `initialize` whose `workspaceFolders` contains
//! exactly that project; `rootPath`/`rootUri` point at the project root, and
//! project/toolchain metadata is attached under `initializationOptions`.
//! Client capabilities, client information, locale, trace settings, and
//! work-done tokens are preserved.
//!
//! Everything here operates on raw [`Value`] payloads rather than
//! `lsp_types::InitializeParams`: `rootPath`/`rootUri` are deprecated in
//! `lsp-types` 0.97 but still travel in the JSON, so rewriting the JSON keeps
//! the broker version-proof and fixture-testable without a transport.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use anyhow::{Result, bail};
use serde_json::{Map, Value, json};

use super::uri;
use crate::{project::Project, toolchain::Toolchain};

/// Resolve the workspace roots to search, in precedence order:
/// `workspaceFolders`, then deprecated `rootUri`, then deprecated `rootPath`,
/// then the process working directory as a compatibility fallback.
pub(crate) fn workspace_roots(raw: &Value, cwd: &Path) -> Vec<PathBuf> {
    if let Some(folders) = raw.get("workspaceFolders").and_then(Value::as_array) {
        let roots = folders
            .iter()
            .filter_map(|folder| folder.get("uri").and_then(Value::as_str))
            .filter_map(|uri| uri::uri_to_path(uri).ok())
            .collect::<Vec<_>>();
        // A present-but-unusable `workspaceFolders` list falls through to the
        // deprecated fields instead of failing discovery outright.
        if !roots.is_empty() {
            return roots;
        }
    }

    if let Some(path) = raw
        .get("rootUri")
        .and_then(Value::as_str)
        .and_then(|uri| uri::uri_to_path(uri).ok())
    {
        return vec![path];
    }

    // `rootPath` is a plain filesystem path, not a URI.
    if let Some(path) = raw.get("rootPath").and_then(Value::as_str) {
        return vec![PathBuf::from(path)];
    }

    vec![cwd.to_path_buf()]
}

/// Rewrite the client initialize parameters for exactly one project root.
///
/// The client payload is preserved wholesale except for the workspace fields
/// and the hapx project/toolchain metadata inside `initializationOptions`.
pub(crate) fn rewritten_initialize(raw: &Value, project: &Project, toolchain: &Toolchain) -> Value {
    let mut rewritten = match raw {
        Value::Object(map) => map.clone(),
        // A malformed payload still needs the project fields attached.
        _ => Map::new(),
    };

    let root = project.root.to_string_lossy().into_owned();
    // Project roots are absolute after discovery, so `path_to_uri` succeeds;
    // the empty fallback keeps this rewrite total for relative fixtures.
    let root_uri = uri::path_to_uri(&project.root).unwrap_or_default();
    let name = project
        .root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "project".to_owned());

    rewritten.insert(
        "workspaceFolders".to_owned(),
        json!([{ "uri": &root_uri, "name": &name }]),
    );
    rewritten.insert("rootUri".to_owned(), Value::String(root_uri));
    rewritten.insert("rootPath".to_owned(), Value::String(root.clone()));

    // Keep client options as the base object and layer hapx metadata on top.
    let mut options = match rewritten.get("initializationOptions") {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    };
    let modules = project
        .modules
        .iter()
        .map(|module| Value::String(module.name.clone()))
        .collect::<Vec<_>>();
    let bundle_name = project
        .bundle_name
        .as_ref()
        .map_or(Value::Null, |name| Value::String(name.clone()));
    options.insert(
        "hapx".to_owned(),
        json!({
            "project": {
                "root": &root,
                "bundleName": bundle_name,
                "modules": modules,
            },
            "toolchain": {
                "name": &toolchain.name,
                "sdk": &toolchain.sdk,
            },
        }),
    );
    rewritten.insert("initializationOptions".to_owned(), Value::Object(options));

    Value::Object(rewritten)
}

/// Merge all backend initialize results into one client result.
///
/// Capability merge rules (docs/arkts-lsp.md):
///
/// - document capability booleans: conservative intersection;
/// - trigger character arrays: stable union with deduplication;
/// - execute commands: stable union;
/// - incompatible non-boolean capabilities that cannot be merged safely fail
///   initialization and identify the affected backend results;
/// - `workspaceFolders.supported` is supplied by the broker;
/// - dynamic workspace change notifications are only advertised when
///   implemented;
/// - `serverInfo` identifies hapx, not an arbitrary backend.
pub(crate) fn merged_initialize_result(results: &[Value], hapx_version: &str) -> Result<Value> {
    let mut capabilities = merge_capabilities(results)?;

    // With no backends there is nothing to advertise, so capabilities stay
    // empty and no broker-only workspace support is injected.
    if !results.is_empty() {
        advertise_workspace_folders(&mut capabilities);
    }

    Ok(json!({
        "capabilities": Value::Object(capabilities),
        "serverInfo": {
            "name": "hapx",
            "version": hapx_version,
        },
    }))
}

/// Extract every backend capability object and merge them recursively.
fn merge_capabilities(results: &[Value]) -> Result<Map<String, Value>> {
    let empty = Value::Object(Map::new());
    let backends = results
        .iter()
        .map(|result| {
            result
                .get("capabilities")
                .filter(|value| value.is_object())
                .unwrap_or(&empty)
        })
        .collect::<Vec<_>>();
    merge_objects("", &backends)
}

/// Capabilities whose silence means "not supported".
///
/// LSP defines an omitted capability as unsupported. The general merge below
/// lets an absent value through because a backend may simply not answer that
/// capability, but the broker advertises a **document** capability on behalf
/// of every project: counting one backend's silence as support would route a
/// request to a backend with no handler for it, which answers `MethodNotFound`.
/// These keys therefore require an explicit `true` from every backend.
const REQUIRE_EXPLICIT_SUPPORT: &[&str] = &["typeHierarchyProvider"];

/// Merge one object level, unioning keys across every backend that has them.
fn merge_objects(path: &str, objects: &[&Value]) -> Result<Map<String, Value>> {
    let mut keys: Vec<&str> = Vec::new();
    for object in objects {
        for key in object
            .as_object()
            .into_iter()
            .flatten()
            .map(|(key, _)| key.as_str())
        {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
    }

    let mut merged = Map::new();
    for key in keys {
        let present = objects
            .iter()
            .filter_map(|object| object.get(key))
            .collect::<Vec<_>>();
        merged.insert(
            key.to_owned(),
            merge_values(&merge_path(path, key), &present, objects.len())?,
        );
    }
    Ok(merged)
}

/// Merge the present values of a single capability key.
///
/// Absent values are ignored, except for [`REQUIRE_EXPLICIT_SUPPORT`] keys,
/// where an absent value counts as `false` (see that constant).
fn merge_values(path: &str, present: &[&Value], peers: usize) -> Result<Value> {
    if present.is_empty() {
        return Ok(Value::Object(Map::new()));
    }

    if present.iter().all(|value| value.is_boolean()) {
        let every_peer_explicit =
            !REQUIRE_EXPLICIT_SUPPORT.contains(&path) || present.len() == peers;
        // Conservative intersection: advertise only when every backend does.
        return Ok(Value::Bool(
            every_peer_explicit && present.iter().all(|value| value.as_bool() == Some(true)),
        ));
    }

    if present.iter().all(|value| is_string_array(value)) {
        return Ok(union_strings(present));
    }

    if present.iter().all(|value| value.is_object()) {
        return Ok(Value::Object(merge_objects(path, present)?));
    }

    let first = present[0];
    if present.iter().all(|value| *value == first) {
        return Ok(first.clone());
    }

    bail!("backend capabilities are incompatible at `{path}`");
}

/// True when `value` is an array whose every element is a string.
fn is_string_array(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.iter().all(Value::is_string))
}

/// Stable union of every string array at one path, deduplicated in first-seen
/// order.
fn union_strings(values: &[&Value]) -> Value {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut merged = Vec::new();
    for value in values {
        for item in value.as_array().into_iter().flatten() {
            if let Some(text) = item.as_str()
                && seen.insert(text)
            {
                merged.push(Value::String(text.to_owned()));
            }
        }
    }
    Value::Array(merged)
}

/// Build the dotted capability path used in incompatibility errors.
fn merge_path(parent: &str, key: &str) -> String {
    if parent.is_empty() {
        key.to_owned()
    } else {
        format!("{parent}.{key}")
    }
}

/// Broker-supplied `workspace.workspaceFolders` support.
///
/// The broker itself owns workspace membership, and dynamic change
/// notifications are not implemented yet, so both fields are forced here
/// regardless of what any backend advertised.
fn advertise_workspace_folders(capabilities: &mut Map<String, Value>) {
    let mut workspace = take_object(capabilities, "workspace");
    let mut folders = take_object(&mut workspace, "workspaceFolders");
    folders.insert("supported".to_owned(), Value::Bool(true));
    folders.insert("changeNotifications".to_owned(), Value::Bool(false));
    workspace.insert("workspaceFolders".to_owned(), Value::Object(folders));
    capabilities.insert("workspace".to_owned(), Value::Object(workspace));
}

/// Remove `key`, returning its object contents and preserving sibling keys.
fn take_object(map: &mut Map<String, Value>, key: &str) -> Map<String, Value> {
    match map.remove(key) {
        Some(Value::Object(inner)) => inner,
        _ => Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::project::Module;

    fn toolchain() -> Toolchain {
        Toolchain {
            kind: "clt".to_owned(),
            main: "hvigorw".to_owned(),
            name: "deveco-5.0".to_owned(),
            root: PathBuf::from("/opt/deveco"),
            sdk: "HarmonyOS 5.0.0".to_owned(),
            status: "ok".to_owned(),
        }
    }

    fn project(root: &str) -> Project {
        Project {
            root: PathBuf::from(root),
            modules: vec![Module {
                name: "entry".to_owned(),
                source_dir: PathBuf::from(root).join("entry"),
                targets: vec!["default".to_owned()],
            }],
            bundle_name: Some("com.example.demo".to_owned()),
        }
    }

    #[test]
    fn workspace_folders_take_precedence_over_deprecated_fields() {
        let raw = json!({
            "workspaceFolders": [
                { "uri": "file:///tmp/apps/first", "name": "first" },
                { "uri": "file:///tmp/apps/second", "name": "second" }
            ],
            "rootUri": "file:///tmp/deprecated-root-uri",
            "rootPath": "/tmp/deprecated-root-path"
        });

        assert_eq!(
            workspace_roots(&raw, Path::new("/tmp/cwd")),
            vec![
                PathBuf::from("/tmp/apps/first"),
                PathBuf::from("/tmp/apps/second")
            ]
        );
    }

    #[test]
    fn workspace_folders_skip_unusable_entries_but_keep_valid_ones() {
        let raw = json!({
            "workspaceFolders": [
                { "name": "missing-uri" },
                { "uri": 42 },
                { "uri": "untitled:Untitled-1" },
                { "uri": "file:///tmp/apps/kept" }
            ],
            "rootPath": "/tmp/deprecated-root-path"
        });

        assert_eq!(
            workspace_roots(&raw, Path::new("/tmp/cwd")),
            vec![PathBuf::from("/tmp/apps/kept")]
        );
    }

    #[test]
    fn empty_or_unusable_workspace_folders_fall_back_to_root_uri() {
        let empty = json!({
            "workspaceFolders": [],
            "rootUri": "file:///tmp/from-root-uri"
        });
        assert_eq!(
            workspace_roots(&empty, Path::new("/tmp/cwd")),
            vec![PathBuf::from("/tmp/from-root-uri")]
        );

        let unusable = json!({
            "workspaceFolders": [{ "uri": "untitled:Untitled-1" }],
            "rootUri": "file:///tmp/from-root-uri"
        });
        assert_eq!(
            workspace_roots(&unusable, Path::new("/tmp/cwd")),
            vec![PathBuf::from("/tmp/from-root-uri")]
        );
    }

    #[test]
    fn root_uri_fallback_decodes_file_uris() {
        let raw = json!({ "rootUri": "file:///tmp/a%20b/%E4%B8%AD%E6%96%87" });
        assert_eq!(
            workspace_roots(&raw, Path::new("/tmp/cwd")),
            vec![PathBuf::from("/tmp/a b/中文")]
        );
    }

    #[test]
    fn root_path_fallback_accepts_plain_paths() {
        let raw = json!({ "rootPath": "/tmp/plain path" });
        assert_eq!(
            workspace_roots(&raw, Path::new("/tmp/cwd")),
            vec![PathBuf::from("/tmp/plain path")]
        );

        // A non-file rootUri is not routable and falls through to rootPath.
        let raw = json!({
            "rootUri": "untitled:Untitled-1",
            "rootPath": "/tmp/plain path"
        });
        assert_eq!(
            workspace_roots(&raw, Path::new("/tmp/cwd")),
            vec![PathBuf::from("/tmp/plain path")]
        );
    }

    #[test]
    fn cwd_fallback_applies_when_no_workspace_information_exists() {
        assert_eq!(
            workspace_roots(&json!({}), Path::new("/tmp/cwd")),
            vec![PathBuf::from("/tmp/cwd")]
        );
        assert_eq!(
            workspace_roots(
                &json!({ "processId": 1, "trace": "off" }),
                Path::new("/tmp/cwd")
            ),
            vec![PathBuf::from("/tmp/cwd")]
        );
    }

    #[test]
    fn every_backend_receives_exactly_one_project_root() {
        let project = project("/tmp/apps/entry");
        let written = rewritten_initialize(&json!({}), &project, &toolchain());
        let expected_uri = uri::path_to_uri(&project.root).unwrap();

        let folders = written["workspaceFolders"].as_array().unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0]["uri"], json!(expected_uri));
        assert_eq!(folders[0]["name"], json!("entry"));
        assert_eq!(written["rootUri"], json!(expected_uri));
        assert_eq!(written["rootPath"], json!("/tmp/apps/entry"));
    }

    #[test]
    fn client_capabilities_locale_and_settings_are_preserved() {
        let raw = json!({
            "processId": 4242,
            "locale": "en-US",
            "trace": "verbose",
            "workDoneToken": "init-1",
            "clientInfo": { "name": "vscode", "version": "1.0" },
            "capabilities": {
                "textDocument": { "hover": { "dynamicRegistration": true } },
                "workspace": { "workspaceFolders": true }
            }
        });

        let written = rewritten_initialize(&raw, &project("/tmp/apps/entry"), &toolchain());

        assert_eq!(written["capabilities"], raw["capabilities"]);
        assert_eq!(written["locale"], json!("en-US"));
        assert_eq!(written["trace"], json!("verbose"));
        assert_eq!(written["workDoneToken"], json!("init-1"));
        assert_eq!(written["clientInfo"], raw["clientInfo"]);
        assert_eq!(written["processId"], json!(4242));
    }

    #[test]
    fn project_metadata_is_isolated_and_client_options_are_retained() {
        let raw = json!({ "initializationOptions": { "ace": { "ohpm": true } } });
        let first = rewritten_initialize(&raw, &project("/tmp/apps/first"), &toolchain());
        let second = rewritten_initialize(&raw, &project("/tmp/apps/second"), &toolchain());

        assert_eq!(
            first["initializationOptions"]["ace"],
            json!({ "ohpm": true })
        );
        assert_eq!(
            first["initializationOptions"]["hapx"]["project"]["root"],
            json!("/tmp/apps/first")
        );
        assert_eq!(
            second["initializationOptions"]["hapx"]["project"]["root"],
            json!("/tmp/apps/second")
        );
        assert_ne!(
            first["initializationOptions"],
            second["initializationOptions"]
        );

        let hapx = &first["initializationOptions"]["hapx"];
        assert_eq!(hapx["project"]["bundleName"], json!("com.example.demo"));
        assert_eq!(hapx["project"]["modules"], json!(["entry"]));
        assert_eq!(hapx["toolchain"]["name"], json!("deveco-5.0"));
        assert_eq!(hapx["toolchain"]["sdk"], json!("HarmonyOS 5.0.0"));
    }

    #[test]
    fn non_object_payloads_and_options_start_from_empty_objects() {
        let bare = Project {
            root: PathBuf::from("/tmp/apps/entry"),
            modules: Vec::new(),
            bundle_name: None,
        };

        let written = rewritten_initialize(&json!([1, 2]), &bare, &toolchain());
        assert_eq!(written["workspaceFolders"].as_array().unwrap().len(), 1);

        let hapx = &written["initializationOptions"]["hapx"];
        assert_eq!(hapx["project"]["bundleName"], Value::Null);
        assert_eq!(hapx["project"]["modules"], json!([]));
        assert_eq!(hapx["project"]["root"], json!("/tmp/apps/entry"));
    }

    #[test]
    fn capability_booleans_intersect_conservatively() {
        let results = vec![
            json!({ "capabilities": { "hoverProvider": true, "definitionProvider": true } }),
            json!({ "capabilities": { "hoverProvider": false, "definitionProvider": true } }),
        ];
        let merged = merged_initialize_result(&results, "0.0.1").unwrap();

        assert_eq!(merged["capabilities"]["hoverProvider"], json!(false));
        assert_eq!(merged["capabilities"]["definitionProvider"], json!(true));

        // Nested booleans intersect the same way.
        let nested = vec![
            json!({ "capabilities": { "completionProvider": { "resolveProvider": true } } }),
            json!({ "capabilities": { "completionProvider": { "resolveProvider": false } } }),
        ];
        let merged = merged_initialize_result(&nested, "0.0.1").unwrap();
        assert_eq!(
            merged["capabilities"]["completionProvider"]["resolveProvider"],
            json!(false)
        );
    }

    #[test]
    fn trigger_characters_and_commands_union_with_deduplication() {
        let results = vec![
            json!({ "capabilities": {
                "completionProvider": { "triggerCharacters": ["a", "b"], "resolveProvider": true },
                "executeCommandProvider": { "commands": ["alpha", "beta"] }
            }}),
            json!({ "capabilities": {
                "completionProvider": { "triggerCharacters": ["b", "c"], "resolveProvider": true },
                "executeCommandProvider": { "commands": ["beta", "gamma"] }
            }}),
        ];
        let merged = merged_initialize_result(&results, "0.0.1").unwrap();

        assert_eq!(
            merged["capabilities"]["completionProvider"]["triggerCharacters"],
            json!(["a", "b", "c"])
        );
        assert_eq!(
            merged["capabilities"]["executeCommandProvider"]["commands"],
            json!(["alpha", "beta", "gamma"])
        );
    }

    #[test]
    fn agreeing_scalars_are_kept_and_missing_capabilities_are_ignored() {
        let results = vec![
            json!({ "capabilities": { "positionEncoding": "utf-8" } }),
            json!({}),
        ];
        let merged = merged_initialize_result(&results, "0.0.1").unwrap();

        assert_eq!(merged["capabilities"]["positionEncoding"], json!("utf-8"));
    }

    #[test]
    fn incompatible_scalar_capabilities_fail_with_the_path() {
        let results = vec![
            json!({ "capabilities": { "positionEncoding": "utf-8" } }),
            json!({ "capabilities": { "positionEncoding": "utf-16" } }),
        ];
        let error = merged_initialize_result(&results, "0.0.1").unwrap_err();
        let message = error.to_string();
        assert!(message.contains("incompatible"));
        assert!(message.contains("positionEncoding"));

        let nested = vec![
            json!({ "capabilities": {
                "semanticTokensProvider": { "legend": { "tokenModifiers": 1 } }
            }}),
            json!({ "capabilities": {
                "semanticTokensProvider": { "legend": { "tokenModifiers": 2 } }
            }}),
        ];
        let error = merged_initialize_result(&nested, "0.0.1").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("semanticTokensProvider.legend.tokenModifiers")
        );
    }

    #[test]
    fn workspace_folders_are_advertised_and_server_info_identifies_hapx() {
        let merged = merged_initialize_result(&[json!({ "capabilities": {} })], "1.2.3").unwrap();

        assert_eq!(
            merged["capabilities"]["workspace"]["workspaceFolders"]["supported"],
            json!(true)
        );
        assert_eq!(
            merged["capabilities"]["workspace"]["workspaceFolders"]["changeNotifications"],
            json!(false)
        );
        assert_eq!(
            merged["serverInfo"],
            json!({ "name": "hapx", "version": "1.2.3" })
        );

        // Backend values for these fields never win over the broker's.
        let backends = vec![json!({ "capabilities": {
            "workspace": { "workspaceFolders": { "supported": false, "changeNotifications": true } }
        } })];
        let merged = merged_initialize_result(&backends, "1.2.3").unwrap();
        assert_eq!(
            merged["capabilities"]["workspace"]["workspaceFolders"]["supported"],
            json!(true)
        );
        assert_eq!(
            merged["capabilities"]["workspace"]["workspaceFolders"]["changeNotifications"],
            json!(false)
        );
    }

    #[test]
    fn type_hierarchy_is_advertised_only_when_every_backend_serves_it() {
        let both = vec![
            json!({ "capabilities": { "typeHierarchyProvider": true } }),
            json!({ "capabilities": { "typeHierarchyProvider": true } }),
        ];
        let merged = merged_initialize_result(&both, "0.0.1").unwrap();
        assert_eq!(merged["capabilities"]["typeHierarchyProvider"], json!(true));

        // Silence is not support for a document capability: a backend that
        // omits the field has no handler, so advertising it would send the
        // request to a project that answers `MethodNotFound`. Missing and an
        // explicit `false` are the same refusal.
        let mixed = vec![
            json!({ "capabilities": { "typeHierarchyProvider": true } }),
            json!({ "capabilities": {} }),
        ];
        let merged = merged_initialize_result(&mixed, "0.0.1").unwrap();
        assert_eq!(
            merged["capabilities"]["typeHierarchyProvider"],
            json!(false)
        );
        let refused = vec![
            json!({ "capabilities": { "typeHierarchyProvider": true } }),
            json!({ "capabilities": { "typeHierarchyProvider": false } }),
        ];
        let merged = merged_initialize_result(&refused, "0.0.1").unwrap();
        assert_eq!(
            merged["capabilities"]["typeHierarchyProvider"],
            json!(false)
        );
    }

    #[test]
    fn empty_results_merge_to_empty_capabilities() {
        let merged = merged_initialize_result(&[], "0.0.1").unwrap();

        assert_eq!(merged["capabilities"], json!({}));
        assert_eq!(
            merged["serverInfo"],
            json!({ "name": "hapx", "version": "0.0.1" })
        );
    }
}
