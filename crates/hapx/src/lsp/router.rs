// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Method routing policy.
//!
//! Routing decisions are represented as data ([`RoutePolicy`]) instead of a
//! large conditional in the event loop. The owner of a document is decided by
//! URI ownership (`uri::owner_index`), broadcast methods reach every running
//! backend, and anything unknown is rejected instead of guessed.

use serde_json::Value;

/// What the broker should do with one method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RoutePolicy {
    /// Route by the URI at `params[uri_pointer]` (requests and notifications).
    Document { uri_pointer: &'static str },
    /// Partition by the URIs at each pointer (e.g. watched-file changes).
    Documents {
        uri_pointers: &'static [&'static str],
    },
    /// Send to every running backend; combine responses with `Aggregation`.
    Broadcast(Aggregation),
    /// `shutdown`/`exit`: broker-managed lifecycle sequence.
    Lifecycle,
    /// Handled by the broker itself, never forwarded.
    BrokerHandled,
    /// Unknown method: `MethodNotFound` for requests, ignored for notifications.
    Unsupported,
}

/// How broadcast request results combine into exactly one client response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Aggregation {
    /// Respond `null` once every target answered (e.g. `shutdown`).
    AwaitAll,
    /// Respond with the first received result (e.g. command execution).
    First,
    /// Flatten result arrays and deduplicate entries (e.g. `workspace/symbol`).
    Concat,
    /// Merge workspace edits from every backend (e.g. `workspace/applyEdit`).
    MergeEdits,
    /// Concatenate per-project `WorkspaceDiagnosticReport.items`.
    MergeWorkspaceDiagnostics,
}

const DOCUMENT_URI: &str = "/textDocument/uri";
/// `inlayHint/resolve` carries no `textDocument`: the hint's versioned `data`
/// names the document it was computed for.
const INLAY_HINT_RESOLVE_URI: &str = "/data/uri";
const WATCHED_FILES: &[&str] = &["/changes"];

/// Call-hierarchy requests carry the item — and its URI — under `item/uri`,
/// not the document-sync shape every `textDocument/*` request uses.
const CALL_HIERARCHY_METHODS: &[&str] =
    &["callHierarchy/incomingCalls", "callHierarchy/outgoingCalls"];

/// Type-hierarchy edge requests carry the document under `item/uri` too, but
/// their method names are their own so the two hierarchies stay independent.
const TYPE_HIERARCHY_METHODS: &[&str] = &["typeHierarchy/supertypes", "typeHierarchy/subtypes"];

/// Document methods routed by `/textDocument/uri`.
const DOCUMENT_METHODS: &[&str] = &[
    "textDocument/didOpen",
    "textDocument/didChange",
    "textDocument/didSave",
    "textDocument/didClose",
    "textDocument/completion",
    "textDocument/hover",
    "textDocument/definition",
    "textDocument/declaration",
    "textDocument/typeDefinition",
    "textDocument/implementation",
    "textDocument/references",
    "textDocument/documentSymbol",
    "textDocument/signatureHelp",
    "textDocument/semanticTokens/full",
    "textDocument/semanticTokens/full/delta",
    "textDocument/semanticTokens/range",
    "textDocument/documentHighlight",
    "textDocument/documentLink",
    "textDocument/foldingRange",
    "textDocument/selectionRange",
    "textDocument/rename",
    "textDocument/prepareRename",
    "textDocument/codeAction",
    "textDocument/codeLens",
    "textDocument/codeLens/resolve",
    "textDocument/formatting",
    "textDocument/rangeFormatting",
    "textDocument/onTypeFormatting",
    "textDocument/linkedEditingRange",
    "textDocument/inlayHint",
    "textDocument/inlineValue",
    "textDocument/moniker",
    "textDocument/prepareCallHierarchy",
    "textDocument/prepareTypeHierarchy",
    "textDocument/willSave",
    "textDocument/willSaveWaitUntil",
    "textDocument/diagnostic",
];

/// Decide what to do with `method`.
pub(crate) fn route(method: &str) -> RoutePolicy {
    // Call hierarchy's two item-based requests carry the document under
    // `item/uri`; they are routed before the `textDocument/*` table so the
    // wrong pointer can never select a document.
    if CALL_HIERARCHY_METHODS.contains(&method) || TYPE_HIERARCHY_METHODS.contains(&method) {
        return RoutePolicy::Document {
            uri_pointer: "/item/uri",
        };
    }
    // A hint's resolve request carries the document only in its versioned
    // `data`, so it is routed before the `textDocument/*` table for the same
    // reason as the hierarchy edges: the wrong pointer can never select a
    // document.
    if method == "inlayHint/resolve" {
        return RoutePolicy::Document {
            uri_pointer: INLAY_HINT_RESOLVE_URI,
        };
    }
    // The document table is consulted first so adding a method there is enough
    // to make it routable by URI.
    if DOCUMENT_METHODS.contains(&method) {
        return RoutePolicy::Document {
            uri_pointer: DOCUMENT_URI,
        };
    }

    match method {
        "workspace/didChangeWatchedFiles" => RoutePolicy::Documents {
            uri_pointers: WATCHED_FILES,
        },
        "workspace/symbol" => RoutePolicy::Broadcast(Aggregation::Concat),
        "workspace/diagnostic" => RoutePolicy::Broadcast(Aggregation::MergeWorkspaceDiagnostics),
        "workspace/applyEdit" => RoutePolicy::Broadcast(Aggregation::MergeEdits),
        "workspace/executeCommand" => RoutePolicy::Broadcast(Aggregation::First),
        "shutdown" => RoutePolicy::Broadcast(Aggregation::AwaitAll),
        // Notifications ignore the aggregation, but the policy stays uniform.
        "workspace/didChangeConfiguration" => RoutePolicy::Broadcast(Aggregation::AwaitAll),
        "exit" => RoutePolicy::Lifecycle,
        // The broker owns these: `initialize`/`initialized` build the sessions,
        // cancellations are rewritten through the pending request map, progress
        // cancellation is rewritten through the token map, `$/setTrace` is
        // validated once and broadcast to every backend session, and dynamic
        // workspace changes are deferred rather than forwarded.
        "initialize"
        | "initialized"
        | "$/cancelRequest"
        | "window/workDoneProgress/cancel"
        | "$/setTrace"
        | "workspace/didChangeWorkspaceFolders" => RoutePolicy::BrokerHandled,
        _ => RoutePolicy::Unsupported,
    }
}

/// Extract the string at `params[uri_pointer]`.
pub(crate) fn document_uri(params: &Value, uri_pointer: &str) -> Option<String> {
    params.pointer(uri_pointer)?.as_str().map(str::to_owned)
}

/// Extract every string at the given pointers (used for watched files).
pub(crate) fn document_uris(params: &Value, uri_pointers: &[&str]) -> Vec<String> {
    let mut uris = Vec::new();
    for pointer in uri_pointers {
        // Only arrays partition: a watched-file change is an object carrying
        // its own `uri`, and an element without one cannot be routed.
        let Some(elements) = params.pointer(pointer).and_then(Value::as_array) else {
            continue;
        };
        uris.extend(
            elements
                .iter()
                .filter_map(|element| element.get("uri").and_then(Value::as_str))
                .map(str::to_owned),
        );
    }
    uris
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn every_document_method_routes_by_document_uri() {
        assert!(!DOCUMENT_METHODS.is_empty());
        for method in DOCUMENT_METHODS {
            assert_eq!(
                route(method),
                RoutePolicy::Document {
                    uri_pointer: "/textDocument/uri"
                },
                "`{method}` must route by document URI"
            );
        }
    }

    #[test]
    fn inlay_hint_resolve_routes_by_its_data_uri() {
        assert_eq!(
            route("inlayHint/resolve"),
            RoutePolicy::Document {
                uri_pointer: "/data/uri"
            }
        );
        assert_eq!(INLAY_HINT_RESOLVE_URI, "/data/uri");
    }

    #[test]
    fn type_hierarchy_edges_route_by_the_item_uri() {
        for method in TYPE_HIERARCHY_METHODS {
            assert_eq!(
                route(method),
                RoutePolicy::Document {
                    uri_pointer: "/item/uri"
                },
                "`{method}` must route by the item URI"
            );
        }
    }

    #[test]
    fn document_uri_pointer_matches_the_table_constant() {
        assert_eq!(DOCUMENT_URI, "/textDocument/uri");
    }

    #[test]
    fn watched_file_changes_are_partitioned_by_uri() {
        assert_eq!(
            route("workspace/didChangeWatchedFiles"),
            RoutePolicy::Documents {
                uri_pointers: &["/changes"]
            }
        );
    }

    #[test]
    fn broadcast_methods_carry_their_aggregation() {
        assert_eq!(
            route("workspace/symbol"),
            RoutePolicy::Broadcast(Aggregation::Concat)
        );
        assert_eq!(
            route("workspace/diagnostic"),
            RoutePolicy::Broadcast(Aggregation::MergeWorkspaceDiagnostics)
        );
        assert_eq!(
            route("workspace/applyEdit"),
            RoutePolicy::Broadcast(Aggregation::MergeEdits)
        );
        assert_eq!(
            route("workspace/executeCommand"),
            RoutePolicy::Broadcast(Aggregation::First)
        );
        assert_eq!(
            route("shutdown"),
            RoutePolicy::Broadcast(Aggregation::AwaitAll)
        );
        assert_eq!(
            route("workspace/didChangeConfiguration"),
            RoutePolicy::Broadcast(Aggregation::AwaitAll)
        );
    }

    #[test]
    fn lifecycle_and_broker_handled_methods_never_reach_a_backend() {
        assert_eq!(route("exit"), RoutePolicy::Lifecycle);
        for method in [
            "initialize",
            "initialized",
            "$/cancelRequest",
            "window/workDoneProgress/cancel",
            "$/setTrace",
            "workspace/didChangeWorkspaceFolders",
        ] {
            assert_eq!(route(method), RoutePolicy::BrokerHandled, "`{method}`");
        }
    }

    #[test]
    fn unknown_methods_are_unsupported() {
        assert_eq!(route("textDocument/x"), RoutePolicy::Unsupported);
        assert_eq!(route("foo/bar"), RoutePolicy::Unsupported);
        assert_eq!(route(""), RoutePolicy::Unsupported);
        // Near misses of known methods stay unsupported instead of guessing.
        assert_eq!(route("textDocument/didOpen2"), RoutePolicy::Unsupported);
        assert_eq!(route("workspace/symbols"), RoutePolicy::Unsupported);
    }

    #[test]
    fn document_uri_reads_only_json_strings() {
        let params = json!({ "textDocument": { "uri": "file:///app/entry/main.ets" } });
        assert_eq!(
            document_uri(&params, "/textDocument/uri").as_deref(),
            Some("file:///app/entry/main.ets")
        );

        let missing = json!({ "textDocument": { "languageId": "ets" } });
        assert_eq!(document_uri(&missing, "/textDocument/uri"), None);

        let wrong_type = json!({ "textDocument": { "uri": 42 } });
        assert_eq!(document_uri(&wrong_type, "/textDocument/uri"), None);

        let empty = json!(null);
        assert_eq!(document_uri(&empty, "/textDocument/uri"), None);
    }

    #[test]
    fn document_uris_partitions_watched_file_changes() {
        let params = json!({
            "changes": [
                { "uri": "file:///app/a/main.ets", "type": 1 },
                { "type": 3 },
                { "uri": "file:///app/b/util.ets", "type": 2 },
                { "uri": 7 },
            ]
        });
        assert_eq!(
            document_uris(&params, &["/changes"]),
            vec!["file:///app/a/main.ets", "file:///app/b/util.ets"]
        );
    }

    #[test]
    fn document_uris_skips_missing_and_non_array_pointers() {
        assert!(document_uris(&json!({}), &["/changes"]).is_empty());
        assert!(document_uris(&json!({ "changes": [] }), &["/changes"]).is_empty());
        assert!(document_uris(&json!({ "changes": "file:///app/a" }), &["/changes"]).is_empty());
        assert!(
            document_uris(
                &json!({ "changes": [{ "uri": "file:///app/a" }] }),
                &["/other"]
            )
            .is_empty()
        );
    }

    #[test]
    fn document_uris_concatenates_every_pointer_in_order() {
        let params = json!({
            "changes": [{ "uri": "file:///app/a" }],
            "extra": [{ "uri": "file:///app/b" }, { "uri": "file:///app/c" }],
        });
        assert_eq!(
            document_uris(&params, &["/changes", "/extra", "/missing"]),
            vec!["file:///app/a", "file:///app/b", "file:///app/c"]
        );
    }
}
