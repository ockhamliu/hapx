// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Workspace result aggregation.
//!
//! Broadcast results combine into exactly one client response. The current
//! policy fails the complete request when any target backend fails; partial
//! success with an explicit warning policy is deferred.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use serde_json::{Value, json};

/// A document position `(line, character)`, ordered lexicographically.
type Pos = (u64, u64);

/// Flatten array results (e.g. `workspace/symbol`) and remove duplicates.
///
/// Items are deduplicated by name, kind, URI, and range, preserving stable
/// project/target order.
pub(crate) fn concat_dedupe(results: &[Value]) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut merged = Vec::new();
    for result in results {
        // Only successful array results contribute; errors and other shapes
        // are skipped so one bad backend cannot corrupt the response.
        let Some(items) = result.as_array() else {
            continue;
        };
        for item in items {
            if seen.insert(dedupe_key(item)) {
                merged.push(item.clone());
            }
        }
    }
    merged
}

/// The deduplication key: name, kind, URI, and canonical range JSON.
///
/// Missing fields degrade to empty values (`u32::MAX` for the kind) so items
/// without location metadata silently deduplicate instead of panicking.
fn dedupe_key(item: &Value) -> (String, u32, String, String) {
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let kind = item
        .get("kind")
        .and_then(Value::as_u64)
        .and_then(|kind| u32::try_from(kind).ok())
        .unwrap_or(u32::MAX);
    let uri = item
        .pointer("/location/uri")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    // WorkspaceSymbol literals carry no range, so the empty object is their key.
    let range = item
        .pointer("/location/range")
        .and_then(|range| serde_json::to_string(range).ok())
        .unwrap_or_else(|| "{}".to_owned());
    (name, kind, uri, range)
}

/// Concatenate the per-project reports of a broadcast `workspace/diagnostic`.
///
/// Each backend answers with the standard `WorkspaceDiagnosticReport` for the
/// project it was started on, so the client-facing report is the union of
/// their `items`. A URI is claimed by one project; if two reports name the same
/// URI, the first project's report wins, matching the stable project order the
/// broker uses everywhere else.
pub(crate) fn merge_workspace_diagnostics(results: &[Value]) -> Value {
    let mut items = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    for result in results {
        let Some(reports) = result.get("items").and_then(Value::as_array) else {
            continue;
        };
        for report in reports {
            let uri = report
                .get("uri")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if let Some(&index) = positions.get(&uri) {
                // A report for a URI one project cannot own should only happen
                // for overlapping discovery roots. Prefer a full report over an
                // `unchanged` one so the client still receives the diagnostics.
                let full =
                    |report: &Value| report.get("kind").and_then(Value::as_str) == Some("full");
                if !full(&items[index]) && full(report) {
                    items[index] = report.clone();
                }
                continue;
            }
            positions.insert(uri, items.len());
            items.push(report.clone());
        }
    }
    json!({ "items": items })
}

/// Merge `workspace/applyEdit` results from every backend.
///
/// Overlapping edits for the same document produce an error instead of
/// silently overwriting one backend's reply. The merged result keeps one
/// `changes` object with edits grouped per document URI.
pub(crate) fn merge_workspace_edits(results: &[Value]) -> Result<Value> {
    let mut changes: serde_json::Map<String, Value> = serde_json::Map::new();
    for result in results {
        // Results without an edit object or without a `changes` map inside it
        // contribute nothing.
        let Some(edits_by_uri) = result.pointer("/edit/changes").and_then(Value::as_object) else {
            continue;
        };
        for (uri, edits) in edits_by_uri {
            let Some(edits_array) = edits.as_array() else {
                continue;
            };
            let document = changes.entry(uri.clone()).or_insert_with(|| json!([]));
            let merged = document
                .as_array_mut()
                .expect("every merged changes entry is an array");
            for edit in edits_array {
                // Edits whose range cannot be parsed are merged as-is but never
                // take part in conflict detection.
                if let Some(range) = text_edit_range(edit)
                    && merged.iter().any(|previous| {
                        text_edit_range(previous).is_some_and(|other| ranges_overlap(range, other))
                    })
                {
                    anyhow::bail!("conflicting workspace edits for {uri}");
                }
                merged.push(edit.clone());
            }
        }
    }
    Ok(json!({ "changes": changes }))
}

/// Parse a `TextEdit` range into `(start, end)` position pairs, or `None`
/// when the value is not shaped like `{ start, end }` of line/character.
fn text_edit_range(edit: &Value) -> Option<(Pos, Pos)> {
    let start = edit.pointer("/range/start")?;
    let end = edit.pointer("/range/end")?;
    let start = (
        start.get("line")?.as_u64()?,
        start.get("character")?.as_u64()?,
    );
    let end = (end.get("line")?.as_u64()?, end.get("character")?.as_u64()?);
    Some((start, end))
}

/// Two ranges conflict when neither begins at or after the other's end.
///
/// Equal and fully contained ranges overlap; adjacent (touching) ranges do
/// not, which lets consecutive edits from separate backends merge.
fn ranges_overlap(a: (Pos, Pos), b: (Pos, Pos)) -> bool {
    a.0 < b.1 && b.0 < a.1
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn symbol(name: &str, kind: u64, uri: &str, start_line: u64, end_line: u64) -> Value {
        json!({
            "name": name,
            "kind": kind,
            "location": {
                "uri": uri,
                "range": {
                    "start": { "line": start_line, "character": 0 },
                    "end": { "line": end_line, "character": 0 },
                },
            },
        })
    }

    fn edit(
        start_line: u64,
        start_character: u64,
        end_line: u64,
        end_character: u64,
        new_text: &str,
    ) -> Value {
        json!({
            "range": {
                "start": { "line": start_line, "character": start_character },
                "end": { "line": end_line, "character": end_character },
            },
            "newText": new_text,
        })
    }

    fn apply_edit(changes: Value) -> Value {
        json!({ "applied": true, "edit": { "changes": changes } })
    }

    #[test]
    fn identical_items_from_two_results_collapse_to_one() {
        let first = symbol("Foo", 12, "file:///app/a/main.ets", 0, 1);
        let duplicate = symbol("Foo", 12, "file:///app/a/main.ets", 0, 1);
        assert_eq!(
            concat_dedupe(&[json!([first.clone()]), json!([duplicate])]),
            vec![first]
        );
    }

    #[test]
    fn items_differing_in_any_key_field_all_survive() {
        let base = symbol("Foo", 12, "file:///app/a/main.ets", 0, 1);
        let other_name = symbol("Bar", 12, "file:///app/a/main.ets", 0, 1);
        let other_kind = symbol("Foo", 13, "file:///app/a/main.ets", 0, 1);
        let other_uri = symbol("Foo", 12, "file:///app/b/main.ets", 0, 1);
        let other_range = symbol("Foo", 12, "file:///app/a/main.ets", 2, 3);
        let merged = concat_dedupe(&[
            json!([base.clone()]),
            json!([
                other_name.clone(),
                other_kind.clone(),
                other_uri.clone(),
                other_range.clone()
            ]),
        ]);
        assert_eq!(merged.len(), 5);
        assert_eq!(merged[0], base);
        // Each later item differs in exactly one key field and must survive.
        assert!(merged.contains(&other_name));
        assert!(merged.contains(&other_kind));
        assert!(merged.contains(&other_uri));
        assert!(merged.contains(&other_range));
    }

    #[test]
    fn order_follows_result_and_array_position() {
        let first = symbol("A", 1, "file:///u", 0, 1);
        let second = symbol("B", 2, "file:///u", 0, 1);
        let third = symbol("C", 3, "file:///u", 0, 1);
        let merged = concat_dedupe(&[
            json!([first.clone(), third.clone()]),
            // Repeats a first-result item; dedupe must keep the first occurrence.
            json!([second.clone(), first.clone()]),
        ]);
        assert_eq!(merged, vec![first, third, second]);
    }

    #[test]
    fn items_missing_location_fields_dedupe_without_panicking() {
        let bare = json!({ "name": "Ghost", "kind": 5 });
        let nameless = json!({ "kind": 9, "location": { "uri": "file:///app/a/main.ets" } });
        let empty = json!({});
        let merged = concat_dedupe(&[
            json!([bare.clone(), bare.clone(), nameless.clone(), empty.clone()]),
            json!([bare.clone(), nameless.clone(), empty.clone()]),
        ]);
        // Degenerate items collapse and never panic; each distinct key stays.
        assert_eq!(merged, vec![bare, nameless, empty]);
    }

    #[test]
    fn workspace_symbol_literal_and_location_forms_share_uri_keys() {
        let located = symbol("Foo", 12, "file:///app/a/main.ets", 0, 1);
        // WorkspaceSymbol `location` literal carries only the URI, so its
        // range key is the empty object and it stays distinct from a located
        // symbol with the same name, kind, and URI.
        let literal = json!({
            "name": "Foo",
            "kind": 12,
            "location": { "uri": "file:///app/a/main.ets" },
        });
        let merged = concat_dedupe(&[
            json!([located.clone(), literal.clone()]),
            json!([literal.clone()]),
        ]);
        assert_eq!(merged, vec![located, literal]);
    }

    #[test]
    fn workspace_diagnostics_concatenate_project_reports_in_order() {
        let first = json!({
            "kind": "full",
            "uri": "file:///app/a/main.ets",
            "version": 1,
            "items": [{ "message": "a" }],
        });
        let second = json!({
            "kind": "full",
            "uri": "file:///app/b/main.ets",
            "version": 1,
            "items": [],
        });
        let duplicate = json!({ "kind": "unchanged", "uri": "file:///app/a/main.ets" });
        let merged = merge_workspace_diagnostics(&[
            json!({ "items": [first.clone(), duplicate] }),
            json!({ "items": [second.clone()] }),
        ]);
        assert_eq!(merged, json!({ "items": [first, second] }));
    }

    #[test]
    fn a_full_report_wins_over_an_earlier_unchanged_one() {
        let unchanged = json!({ "kind": "unchanged", "uri": "file:///app/a/main.ets" });
        let full = json!({
            "kind": "full",
            "uri": "file:///app/a/main.ets",
            "items": [{ "message": "a" }],
        });
        let merged = merge_workspace_diagnostics(&[
            json!({ "items": [unchanged.clone()] }),
            json!({ "items": [full.clone()] }),
        ]);
        assert_eq!(merged, json!({ "items": [full] }));

        // A later unchanged report never replaces a full one.
        let merged = merge_workspace_diagnostics(&[
            json!({ "items": [full.clone()] }),
            json!({ "items": [unchanged] }),
        ]);
        assert_eq!(merged, json!({ "items": [full] }));
    }

    #[test]
    fn workspace_diagnostics_ignore_malformed_reports() {
        assert_eq!(
            merge_workspace_diagnostics(&[Value::Null, json!({}), json!({ "items": "no" })]),
            json!({ "items": [] })
        );
    }

    #[test]
    fn non_conflicting_edits_merge_by_uri() {
        let first_result = apply_edit(json!({
            "file:///app/a/main.ets": [edit(0, 0, 1, 0, "header")],
            "file:///app/b/main.ets": [edit(3, 0, 4, 0, "footer")],
        }));
        let second_result = apply_edit(json!({
            "file:///app/a/main.ets": [edit(5, 0, 6, 0, "body")],
        }));
        let merged = merge_workspace_edits(&[first_result, second_result]).unwrap();
        assert_eq!(
            merged,
            json!({
                "changes": {
                    "file:///app/a/main.ets": [
                        edit(0, 0, 1, 0, "header"),
                        edit(5, 0, 6, 0, "body"),
                    ],
                    "file:///app/b/main.ets": [edit(3, 0, 4, 0, "footer")],
                }
            })
        );
    }

    #[test]
    fn overlapping_edits_on_one_document_conflict() {
        let first_result = apply_edit(json!({
            "file:///app/a/main.ets": [edit(1, 0, 3, 0, "x")],
        }));
        let second_result = apply_edit(json!({
            "file:///app/a/main.ets": [edit(1, 5, 4, 0, "y")],
        }));
        let error = merge_workspace_edits(&[first_result, second_result]).unwrap_err();
        assert!(error.to_string().contains("conflicting workspace edits"));
        assert!(error.to_string().contains("file:///app/a/main.ets"));
    }

    #[test]
    fn contained_and_equal_ranges_also_conflict() {
        let contained = apply_edit(json!({
            "file:///app/a/main.ets": [edit(1, 0, 5, 0, "outer"), edit(2, 0, 3, 0, "inner")],
        }));
        let error = merge_workspace_edits(&[contained]).unwrap_err();
        assert!(error.to_string().contains("conflicting workspace edits"));
        assert!(error.to_string().contains("file:///app/a/main.ets"));

        let equal = apply_edit(json!({
            "file:///app/a/main.ets": [edit(1, 0, 2, 0, "a"), edit(1, 0, 2, 0, "b")],
        }));
        assert!(merge_workspace_edits(&[equal]).is_err());
    }

    #[test]
    fn adjacent_touching_edits_do_not_conflict() {
        let first_result = apply_edit(json!({
            "file:///app/a/main.ets": [edit(0, 0, 1, 0, "a"), edit(3, 5, 4, 0, "c")],
        }));
        let second_result = apply_edit(json!({
            "file:///app/a/main.ets": [edit(1, 0, 3, 5, "b")],
        }));
        let merged = merge_workspace_edits(&[first_result, second_result]).unwrap();
        let edits = merged["changes"]["file:///app/a/main.ets"]
            .as_array()
            .expect("merged edits stay an array");
        // Edits keep their result order: first result's edits, then the second.
        let texts: Vec<_> = edits
            .iter()
            .map(|edit| edit["newText"].as_str().unwrap())
            .collect();
        assert_eq!(texts, vec!["a", "c", "b"]);
    }

    #[test]
    fn empty_results_produce_an_empty_changes_object() {
        assert_eq!(
            merge_workspace_edits(&[]).unwrap(),
            json!({ "changes": {} })
        );
    }

    #[test]
    fn results_without_an_edit_or_changes_are_skipped() {
        let no_edit = json!({ "applied": true });
        let edit_without_changes = json!({
            "applied": false,
            "edit": { "documentChanges": [] },
        });
        let non_object_changes = json!({ "applied": true, "edit": { "changes": [] } });
        let valid = apply_edit(json!({
            "file:///app/a/main.ets": [edit(0, 0, 1, 0, "x")],
        }));
        let merged =
            merge_workspace_edits(&[no_edit, edit_without_changes, non_object_changes, valid])
                .unwrap();
        assert_eq!(
            merged,
            json!({
                "changes": {
                    "file:///app/a/main.ets": [edit(0, 0, 1, 0, "x")],
                }
            })
        );
    }

    #[test]
    fn non_array_results_are_skipped_without_panicking() {
        let item = symbol("Foo", 12, "file:///app/a/main.ets", 0, 1);
        let results = [
            json!([item.clone()]),
            json!({ "error": { "code": -32603, "message": "boom" } }),
            json!(null),
            json!(42),
            json!("not an array"),
        ];
        assert_eq!(concat_dedupe(&results), vec![item]);
    }
}
