//! The layout tree model shared by display and input.
//!
//! `commands::ui` owns no tree knowledge any more: a raw `dumpLayout` document
//! is summarized into [`LayoutNode`], and both `ui layout` (including
//! `--element-id`) and `ui click --element-id` consume that same tree. Bounds
//! decoding, hit test normalization and the id lookup therefore have one
//! implementation and the display and click facts cannot drift apart.
//!
//! Selection is an element set, not one node: the raw document is
//! matched first so a deep element survives afterwards applying `--mode` and
//! `--depth` to each selected subtree. The model, its selection rules and the
//! dump mechanism plan are pure; the device seam that runs the plan lives in
//! [`device`](super::device).

use std::path::Path;

use anyhow::{Context as _, Result, bail};
use serde::Serialize;
use serde_json::Value;

use super::bounds::Bounds;
use crate::process;

const OUTPUT_MARKER: &str = "__HAPX_LAYOUT_OUTPUT__";
// HDC may return success after a failed remote shell command. Carry both the
// dump and local-read outcomes inside stdout and parse them explicitly.
const DUMP_STATUS: &str = "__HAPX_LAYOUT_DUMP_STATUS__";
const READ_STATUS: &str = "__HAPX_LAYOUT_READ_STATUS__";

/// How much of the layout tree to expose to the caller.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Mode {
    /// Keep the tree as dumped, limited by `--depth` only.
    Full,
    /// Drop nodes that carry no id, text or interactivity, then apply depth.
    Simplified,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum BoundsState {
    /// The node has no string bounds attribute.
    #[default]
    Missing,
    /// The node has a bounds attribute that does not decode to four integers.
    Invalid,
    /// The node has decoded bounds.
    Parsed,
}

/// One normalized layout node: the single layout fact both consumers read.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LayoutNode {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    node_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bounds: Option<Bounds>,
    #[serde(skip_serializing_if = "is_false")]
    clickable: bool,
    #[serde(skip_serializing_if = "is_false")]
    long_clickable: bool,
    #[serde(skip_serializing_if = "is_false")]
    scrollable: bool,
    #[serde(skip_serializing_if = "is_false")]
    checkable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    hit_test_behavior: Option<String>,
    children: Vec<LayoutNode>,
    /// Distinguishes "no bounds" from "unparsable bounds" for the click
    /// projection without changing the serialized layout shape.
    #[serde(skip)]
    bounds_state: BoundsState,
}

/// Which device windows a layout query dumps.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WindowScope {
    /// The device's current focus window, discovered explicitly.
    Focus,
    /// One numeric window id supplied by the caller.
    Window(u32),
    /// Every window the device lists, including rows the default
    /// `ui window list` filter hides.
    All,
}

impl WindowScope {
    /// Resolve the flags before any external command runs.
    ///
    /// clap also declares the conflict, so a normal invocation is refused at
    /// parse time; this resolver keeps the same rule at the domain boundary for
    /// callers that built the request without clap.
    pub(crate) fn new(window_id: Option<u32>, all_windows: bool) -> Result<Self> {
        match (window_id, all_windows) {
            (Some(_), true) => {
                bail!("--window-id and --all-windows cannot be used together")
            }
            (Some(id), false) => Ok(Self::Window(id)),
            (None, true) => Ok(Self::All),
            (None, false) => Ok(Self::Focus),
        }
    }
}

/// Select the layout elements the caller asked for, in document order.
///
/// One document per dumped window, in the order the windows were discovered.
/// Without an element id each document contributes its root element; otherwise
/// every exact id match contributes its own subtree. Matching runs against the
/// complete raw document, so `--mode` and `--depth` are applied afterwards to
/// each selected subtree and cannot hide a deep match. A selected element is
/// the depth `0` root of its subtree; `depth = 0` keeps unlimited depth.
///
/// Duplicates are preserved on purpose: two distinct elements that share an id
/// are two results, and an ancestor match keeps its descendant match inside it.
pub(crate) fn select(
    documents: &[Value],
    mode: Mode,
    depth: usize,
    element_id: Option<&str>,
) -> Vec<LayoutNode> {
    let mut elements = Vec::new();
    for document in documents {
        let Some(element_id) = element_id else {
            elements.push(materialize(document, mode, depth));
            continue;
        };
        elements.extend(
            matching_documents(document, element_id)
                .into_iter()
                .map(|value| materialize(value, mode, depth)),
        );
    }
    elements
}

fn materialize(value: &Value, mode: Mode, depth: usize) -> LayoutNode {
    match mode {
        Mode::Full => summarize(value, depth, 0),
        Mode::Simplified => collapse(summarize(value, 0, 0), depth),
    }
}

fn matching_documents<'a>(value: &'a Value, id: &str) -> Vec<&'a Value> {
    let mut matches = Vec::new();
    collect_documents(value, id, &mut matches);
    matches
}

fn collect_documents<'a>(value: &'a Value, id: &str, matches: &mut Vec<&'a Value>) {
    let attributes = value.get("attributes").unwrap_or(value);
    if non_empty_attribute(attributes, "id").as_deref() == Some(id) {
        matches.push(value);
    }
    for child in value
        .get("children")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        collect_documents(child, id, matches);
    }
}

/// Resolve one node id to the device click coordinate.
///
/// A missing id, a duplicate id, absent bounds and undecodable bounds all keep
/// their historical messages. A midpoint outside the `i32` input range is
/// reported as invalid bounds because the device input vocabulary cannot carry
/// it.
pub(crate) fn resolve_center(value: &Value, id: &str) -> Result<(i32, i32)> {
    let matches = matching_documents(value, id);
    let Some(matched) = matches.first() else {
        bail!("node \"{id}\" not found");
    };
    if matches.len() > 1 {
        bail!("multiple nodes found with id \"{id}\"");
    }
    let node = summarize(matched, 0, 0);
    let bounds = match (node.bounds, node.bounds_state) {
        (Some(bounds), _) => bounds,
        (None, BoundsState::Invalid) => bail!("node \"{id}\" has invalid bounds"),
        (None, BoundsState::Missing | BoundsState::Parsed) => {
            bail!("node \"{id}\" has no bounds")
        }
    };
    let (x, y) = bounds.center();
    match (i32::try_from(x), i32::try_from(y)) {
        (Ok(x), Ok(y)) => Ok((x, y)),
        _ => bail!("node \"{id}\" has invalid bounds"),
    }
}

/// Normalize one raw `dumpLayout` node, keeping children while `max_depth`
/// allows them (`0` means unlimited, the root counts as depth one).
pub(crate) fn summarize(value: &Value, max_depth: usize, depth: usize) -> LayoutNode {
    let attributes = value.get("attributes").unwrap_or(value);
    let (bounds, bounds_state) = decode_bounds(attributes.get("bounds"));
    let mut node = LayoutNode {
        id: non_empty_attribute(attributes, "id"),
        node_type: non_empty_attribute(attributes, "type"),
        text: non_empty_attribute(attributes, "originalText"),
        bounds,
        clickable: bool_attribute(attributes, "clickable"),
        long_clickable: bool_attribute(attributes, "longClickable"),
        scrollable: bool_attribute(attributes, "scrollable"),
        checkable: bool_attribute(attributes, "checkable"),
        hit_test_behavior: normalize_hit_test_behavior(attributes),
        children: Vec::new(),
        bounds_state,
    };
    if max_depth == 0 || depth + 1 < max_depth {
        node.children = value
            .get("children")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|child| summarize(child, max_depth, depth + 1))
            .collect();
    }
    node
}

/// Drop nodes that contribute no id, text or interaction, then apply depth.
pub(crate) fn collapse(node: LayoutNode, max_depth: usize) -> LayoutNode {
    collapse_nodes(node, true, 0, max_depth)
        .pop()
        .expect("the root layout node is always retained")
}

fn collapse_nodes(
    mut node: LayoutNode,
    is_root: bool,
    depth: usize,
    max_depth: usize,
) -> Vec<LayoutNode> {
    let emitted = is_root
        || node.id.is_some()
        || node.text.is_some()
        || node.clickable
        || node.long_clickable
        || node.scrollable
        || node.checkable;
    if !emitted {
        return node
            .children
            .into_iter()
            .flat_map(|child| collapse_nodes(child, false, depth, max_depth))
            .collect();
    }

    let children = std::mem::take(&mut node.children);
    if max_depth == 0 || depth + 1 < max_depth {
        node.children = children
            .into_iter()
            .flat_map(|child| collapse_nodes(child, false, depth + 1, max_depth))
            .collect();
    }
    vec![node]
}

/// Render a layout subtree as the human table (`type#id [bounds] "text"`).
pub(crate) fn render(node: &LayoutNode) -> String {
    let mut lines = vec![render_node(node)];
    render_children(node, 1, &mut lines);
    lines.join("\n")
}

/// Render the element set: one subtree per selected element, each in turn.
///
/// The shape does not switch between a single object and a collection
/// one element renders exactly like one tree, several render
/// back-to-back with a single newline between them.
pub(crate) fn render_all(nodes: &[LayoutNode]) -> String {
    nodes.iter().map(render).collect::<Vec<_>>().join("\n")
}

fn render_children(node: &LayoutNode, depth: usize, lines: &mut Vec<String>) {
    for child in &node.children {
        lines.push(format!("{}{}", "  ".repeat(depth), render_node(child)));
        render_children(child, depth + 1, lines);
    }
}

fn render_node(node: &LayoutNode) -> String {
    let mut parts = Vec::new();
    match (node.node_type.as_deref(), node.id.as_deref()) {
        (Some(node_type), Some(id)) => parts.push(format!("{node_type}#{id}")),
        (Some(node_type), None) => parts.push(node_type.to_owned()),
        (None, Some(id)) => parts.push(format!("#{id}")),
        (None, None) => {}
    }
    parts.push(
        node.bounds
            .map_or_else(|| "[]".to_owned(), |bounds| bounds.to_string()),
    );
    if let Some(text) = &node.text {
        parts.push(serde_json::to_string(text).unwrap_or_else(|_| format!("\"{text}\"")));
    }
    if node.clickable {
        parts.push("clickable".to_owned());
    }
    if node.long_clickable {
        parts.push("longClickable".to_owned());
    }
    if node.scrollable {
        parts.push("scrollable".to_owned());
    }
    if node.checkable {
        parts.push("checkable".to_owned());
    }
    parts.join(" ")
}

fn decode_bounds(value: Option<&Value>) -> (Option<Bounds>, BoundsState) {
    let Some(text) = value.and_then(Value::as_str) else {
        return (None, BoundsState::Missing);
    };
    match Bounds::parse(text) {
        Some(bounds) => (Some(bounds), BoundsState::Parsed),
        None => (None, BoundsState::Invalid),
    }
}

fn non_empty_attribute(attributes: &Value, name: &str) -> Option<String> {
    attributes
        .get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn bool_attribute(attributes: &Value, name: &str) -> bool {
    attributes
        .get(name)
        .is_some_and(|value| value.as_bool() == Some(true) || value.as_str() == Some("true"))
}

fn normalize_hit_test_behavior(attributes: &Value) -> Option<String> {
    let value = attributes.get("hitTestBehavior")?.as_str()?;
    if value.is_empty() || value == "HitTestMode.Default" {
        None
    } else {
        Some(
            value
                .strip_prefix("HitTestMode.")
                .unwrap_or(value)
                .to_owned(),
        )
    }
}

fn is_false(value: &bool) -> bool {
    !value
}

/// One device-side command creates, reads and removes the JSON dump.
pub(crate) fn dump_command(
    hdc: &Path,
    serial: &str,
    window: Option<u32>,
    process_id: u32,
) -> process::CommandSpec {
    let remote = format!("/data/local/tmp/hapx-layout-{process_id}.json");
    let mut dump = vec![
        "uitest".to_owned(),
        "dumpLayout".to_owned(),
        "-p".to_owned(),
        remote.clone(),
    ];
    if let Some(window) = window {
        dump.extend(["-w".to_owned(), window.to_string()]);
    }
    let dump = dump.join(" ");
    let script = format!(
        "trap 'rm -f {remote}' EXIT; \
         hapx_status=0; hapx_log=$({dump} 2>&1) || hapx_status=$?; \
         printf '%s\\n' \"$hapx_log\"; printf '\\n{DUMP_STATUS} %s\\n' \"$hapx_status\"; \
         if [ \"$hapx_status\" -ne 0 ]; then exit 0; fi; \
         printf '\\n{OUTPUT_MARKER}\\n'; cat {remote} 2>&1; hapx_read_status=$?; \
         printf '\\n{READ_STATUS} %s\\n' \"$hapx_read_status\""
    );
    process::CommandSpec::new(hdc).args(["-t", serial, "shell", &script])
}

/// Parse the received dump into the raw document the model summarizes.
pub(crate) fn parse_dump(bytes: &[u8]) -> Result<Value> {
    serde_json::from_slice(bytes).context("device layout dump is not valid JSON")
}

pub(crate) fn split_output(output: &str) -> Result<(&str, &str)> {
    // Status markers must only be searched in the frame header. Layout text
    // is arbitrary JSON and may legally contain the same marker string.
    let (status_region, payload_and_read_status) = output
        .split_once(OUTPUT_MARKER)
        .map_or((output, None), |(header, payload)| (header, Some(payload)));
    let (logs, after_dump_status) = status_region
        .rsplit_once(DUMP_STATUS)
        .with_context(|| format!("layout command did not return the {DUMP_STATUS} status"))?;
    let (dump_status, _) = after_dump_status
        .split_once('\n')
        .with_context(|| format!("layout command returned an incomplete {DUMP_STATUS} status"))?;
    let dump_status = parse_status(dump_status, DUMP_STATUS)?;
    if dump_status != 0 {
        let diagnostic = logs.trim();
        bail!(
            "device layout dump failed with status {dump_status}: {}",
            if diagnostic.is_empty() {
                "uitest returned no diagnostic"
            } else {
                diagnostic
            }
        );
    }
    let payload_and_read_status = payload_and_read_status
        .with_context(|| format!("layout command did not return the {OUTPUT_MARKER} payload"))?;
    let (payload, read_status) = payload_and_read_status
        .rsplit_once(READ_STATUS)
        .with_context(|| format!("layout command did not return the {READ_STATUS} status"))?;
    let read_status = parse_status(read_status, READ_STATUS)?;
    if read_status != 0 {
        let diagnostic = payload.trim();
        bail!(
            "device layout dump could not be read with status {read_status}: {}",
            if diagnostic.is_empty() {
                "cat returned no diagnostic"
            } else {
                diagnostic
            }
        );
    }
    Ok((logs.trim(), payload.trim()))
}

fn parse_status(value: &str, marker: &str) -> Result<i32> {
    value
        .trim()
        .parse()
        .with_context(|| format!("layout command returned an invalid {marker} status"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Mode, collapse, render, resolve_center, select, summarize};

    fn normalized(value: &serde_json::Value) -> super::LayoutNode {
        summarize(value, 0, 0)
    }

    #[test]
    fn layout_renders_an_indented_tree() {
        let value = json!({
            "attributes": {
                "type": "Column",
                "bounds": "[0,0][720,1280]"
            },
            "children": [{
                "attributes": {
                    "id": "submit",
                    "type": "Button",
                    "originalText": "Save\nnow",
                    "bounds": "[20,30][120,80]",
                    "clickable": "true"
                },
                "children": [{
                    "attributes": {
                        "type": "Text",
                        "originalText": "Ready",
                        "bounds": "[25,35][90,60]"
                    }
                }]
            }]
        });

        assert_eq!(
            super::render(&normalized(&value)),
            "Column [0,0,720,1280]\n  Button#submit [20,30,120,80] \"Save\\nnow\" clickable\n    Text [25,35,90,60] \"Ready\""
        );
    }

    #[test]
    fn full_layout_depth_counts_the_root_as_one() {
        let value = json!({
            "attributes": { "type": "Root" },
            "children": [{
                "attributes": { "type": "Child" },
                "children": [{ "attributes": { "type": "Grandchild" } }]
            }]
        });

        assert_eq!(
            super::render(&summarize(&value, 2, 0)),
            "Root []\n  Child []"
        );
    }

    #[test]
    fn simplified_layout_collapses_meaningless_wrappers() {
        let value = json!({
            "attributes": { "type": "Root" },
            "children": [{
                "attributes": { "type": "Wrapper" },
                "children": [{
                    "attributes": { "type": "NestedWrapper" },
                    "children": [{
                        "attributes": {
                            "id": "submit",
                            "type": "Button",
                            "clickable": "true"
                        }
                    }]
                }]
            }]
        });

        assert_eq!(
            super::render(&collapse(summarize(&value, 0, 0), 0)),
            "Root []\n  Button#submit [] clickable"
        );
    }

    #[test]
    fn simplified_layout_keeps_text_and_interactive_nodes() {
        let value = json!({
            "attributes": { "type": "Root" },
            "children": [
                { "attributes": { "type": "Text", "originalText": "Hello" } },
                { "attributes": { "type": "List", "scrollable": "true" } },
                { "attributes": { "type": "Check", "checkable": true } }
            ]
        });

        assert_eq!(
            super::render(&collapse(summarize(&value, 0, 0), 0)),
            "Root []\n  Text [] \"Hello\"\n  List [] scrollable\n  Check [] checkable"
        );
    }

    #[test]
    fn simplified_depth_is_applied_after_collapsing() {
        let value = json!({
            "attributes": { "type": "Root" },
            "children": [{
                "attributes": { "type": "Wrapper" },
                "children": [{
                    "attributes": { "id": "outer", "type": "Box" },
                    "children": [{
                        "attributes": { "id": "inner", "type": "Button" }
                    }]
                }]
            }]
        });

        assert_eq!(
            super::render(&collapse(summarize(&value, 0, 0), 2)),
            "Root []\n  Box#outer []"
        );
    }

    #[test]
    fn normalized_layout_json_matches_devecocli_shape() {
        let value = json!({
            "attributes": {
                "id": "submit",
                "type": "Button",
                "originalText": "Save",
                "bounds": "[1,2][3,4]",
                "clickable": "true",
                "scrollable": "false",
                "hitTestBehavior": "HitTestMode.Block"
            }
        });

        assert_eq!(
            serde_json::to_value(normalized(&value)).unwrap(),
            json!({
                "id": "submit",
                "type": "Button",
                "text": "Save",
                "bounds": [1, 2, 3, 4],
                "clickable": true,
                "hitTestBehavior": "Block",
                "children": []
            })
        );
    }

    #[test]
    fn layout_selection_supports_modes_depth_and_ids() {
        let value = json!({
            "attributes": { "type": "Root" },
            "children": [{
                "attributes": { "type": "Wrapper" },
                "children": [{
                    "attributes": { "id": "target", "type": "Button", "originalText": "Save" },
                    "children": [{ "attributes": { "id": "nested", "type": "Text" } }]
                }]
            }]
        });

        let full = select(std::slice::from_ref(&value), Mode::Full, 2, None);
        assert_eq!(full.len(), 1);
        assert_eq!(full[0].children.len(), 1);
        assert!(full[0].children[0].children.is_empty());

        let target = select(
            std::slice::from_ref(&value),
            Mode::Simplified,
            0,
            Some("target"),
        );
        assert_eq!(target.len(), 1);
        assert_eq!(target[0].id.as_deref(), Some("target"));
        assert_eq!(target[0].text.as_deref(), Some("Save"));

        assert!(select(&[value], Mode::Full, 0, Some("missing")).is_empty());
    }

    #[test]
    fn selection_matches_the_full_document_before_applying_mode_and_depth() {
        let value = json!({
            "attributes": { "type": "Root" },
            "children": [{
                "attributes": { "type": "Wrapper" },
                "children": [{
                    "attributes": { "type": "NestedWrapper" },
                    "children": [{
                        "attributes": { "id": "deep", "type": "Button" },
                        "children": [{ "attributes": { "id": "inner", "type": "Text" } }]
                    }]
                }]
            }]
        });

        // `--depth 1` must not hide the element: the match happens first and
        // the selected element is the depth-0 root of its subtree.
        let depth_one = select(std::slice::from_ref(&value), Mode::Full, 1, Some("deep"));
        assert_eq!(depth_one.len(), 1);
        assert_eq!(render(&depth_one[0]), "Button#deep []");
        assert!(depth_one[0].children.is_empty());

        // `--depth 2` keeps one level below the selected element.
        let depth_two = select(std::slice::from_ref(&value), Mode::Full, 2, Some("deep"));
        assert_eq!(render(&depth_two[0]), "Button#deep []\n  Text#inner []");

        // A simplified subtree keeps the selected root even though it sits
        // below wrappers that simplified mode drops.
        let simplified = select(&[value], Mode::Simplified, 0, Some("deep"));
        assert_eq!(render(&simplified[0]), "Button#deep []\n  Text#inner []");
    }

    #[test]
    fn selection_keeps_every_match_in_document_order_without_deduplicating() {
        let value = json!({
            "attributes": { "id": "target", "type": "Column" },
            "children": [
                { "attributes": { "id": "target", "type": "Button" } },
                {
                    "attributes": { "type": "Row" },
                    "children": [{
                        "attributes": { "id": "target", "type": "Text" },
                        "children": [{ "attributes": { "id": "target", "type": "Span" } }]
                    }]
                }
            ]
        });

        let elements = select(&[value], Mode::Full, 1, Some("target"));
        // The root, the child button, the row's text and its descendant span
        // are four distinct elements: ancestors and descendants both remain.
        assert_eq!(
            elements
                .iter()
                .map(|element| element.node_type.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["Column", "Button", "Text", "Span"]
        );
    }

    #[test]
    fn selection_spans_documents_in_the_order_they_were_dumped() {
        let first = json!({
            "attributes": { "type": "First" },
            "children": [{ "attributes": { "id": "shared", "type": "Text" } }]
        });
        let second = json!({
            "attributes": { "type": "Second" },
            "children": [{ "attributes": { "id": "shared", "type": "Text" } }]
        });

        let roots = select(&[first, second], Mode::Full, 0, None);
        assert_eq!(
            roots
                .iter()
                .map(|root| root.node_type.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["First", "Second"]
        );
    }

    #[test]
    fn depth_zero_keeps_unlimited_depth_of_each_selected_subtree() {
        let value = json!({
            "attributes": { "id": "target" },
            "children": [{
                "attributes": { "type": "Child" },
                "children": [{ "attributes": { "type": "Grandchild" } }]
            }]
        });

        let elements = select(&[value], Mode::Full, 0, Some("target"));
        assert_eq!(
            render(&elements[0]),
            "#target []\n  Child []\n    Grandchild []"
        );
    }

    #[test]
    fn layout_helpers_cover_nested_ids_bounds_and_hit_test_variants() {
        let value = json!({
            "attributes": { "id": "root" },
            "children": [
                { "attributes": { "id": "target", "bounds": "[-1,2][9,12]" } },
                { "id": "target", "bounds": "[0,0][2,2]" }
            ]
        });
        assert_eq!(select(&[value], Mode::Full, 0, Some("target")).len(), 2);

        assert_eq!(
            super::normalize_hit_test_behavior(&json!({"hitTestBehavior":"HitTestMode.Block"})),
            Some("Block".to_owned())
        );
        assert_eq!(
            super::normalize_hit_test_behavior(&json!({"hitTestBehavior":"Custom"})),
            Some("Custom".to_owned())
        );
        assert_eq!(
            super::normalize_hit_test_behavior(&json!({"hitTestBehavior":"HitTestMode.Default"})),
            None
        );
        assert_eq!(super::normalize_hit_test_behavior(&json!({})), None);
    }

    #[test]
    fn node_resolution_handles_unique_missing_duplicate_and_invalid_bounds() {
        let unique = json!({
            "attributes": { "id": "target", "bounds": "[0,1][9,10]" }
        });
        assert_eq!(resolve_center(&unique, "target").unwrap(), (5, 6));

        let normalized_bounds = json!({ "id": "target", "bounds": "[-10,-5][0,5]" });
        assert_eq!(
            resolve_center(&normalized_bounds, "target").unwrap(),
            (-4, 0)
        );

        assert!(
            resolve_center(&unique, "missing")
                .unwrap_err()
                .to_string()
                .contains("not found")
        );
        assert!(
            resolve_center(
                &json!({"children":[unique.clone(), unique.clone()]}),
                "target"
            )
            .unwrap_err()
            .to_string()
            .contains("multiple nodes")
        );
        assert!(
            resolve_center(&json!({"id":"target"}), "target")
                .unwrap_err()
                .to_string()
                .contains("no bounds")
        );
        assert!(
            resolve_center(&json!({"id":"target","bounds":"[1,2]"}), "target")
                .unwrap_err()
                .to_string()
                .contains("invalid bounds")
        );
        // A non-string bounds value is "no bounds", as before.
        assert!(
            resolve_center(&json!({"id":"target","bounds":42}), "target")
                .unwrap_err()
                .to_string()
                .contains("no bounds")
        );
        // A midpoint outside the device input range is not representable.
        assert!(
            resolve_center(
                &json!({"id":"target","bounds":"[3000000000,0][3000000000,10]"}),
                "target"
            )
            .unwrap_err()
            .to_string()
            .contains("invalid bounds")
        );
    }

    #[test]
    fn layout_dump_command_keeps_window_and_cleans_up_in_one_call() {
        let command =
            super::dump_command(std::path::Path::new("/sdk/hdc"), "device-1", Some(9), 42);
        let script = command.args.last().unwrap().to_string_lossy();
        assert!(script.contains("dumpLayout"));
        assert!(script.contains("-w 9"));
        assert!(script.contains("cat /data/local/tmp/hapx-layout-42.json"));
        assert!(script.contains("rm -f /data/local/tmp/hapx-layout-42.json"));
        assert!(script.contains(super::OUTPUT_MARKER));
        assert!(script.contains(super::DUMP_STATUS));
        assert!(script.contains(super::READ_STATUS));

        let without_window = super::dump_command(std::path::Path::new("hdc"), "device-1", None, 1);
        assert!(
            !without_window
                .args
                .last()
                .unwrap()
                .to_string_lossy()
                .contains("-w ")
        );
    }

    #[test]
    fn layout_dump_rejects_invalid_json_with_the_frozen_message() {
        let error = super::parse_dump(b"not json").unwrap_err();
        assert_eq!(error.to_string(), "device layout dump is not valid JSON");
    }

    #[test]
    fn layout_output_keeps_device_failures_when_hdc_returns_success() {
        let dump_failure = super::split_output(&format!(
            "dumpLayout failed on the device\n\n{} 9\n",
            super::DUMP_STATUS
        ))
        .unwrap_err();
        assert!(
            dump_failure
                .to_string()
                .contains("dumpLayout failed on the device")
        );

        let read_failure = super::split_output(&format!(
            "{} 0\n{}\nFileTransfer failed: connection reset\n{} 1\n",
            super::DUMP_STATUS,
            super::OUTPUT_MARKER,
            super::READ_STATUS
        ))
        .unwrap_err();
        assert!(
            read_failure
                .to_string()
                .contains("FileTransfer failed: connection reset")
        );
    }

    #[test]
    fn layout_control_markers_inside_layout_text_are_retained() {
        let payload = format!(
            r#"{{"attributes":{{"originalText":"{} {} {}"}}}}"#,
            super::DUMP_STATUS,
            super::OUTPUT_MARKER,
            super::READ_STATUS
        );
        let output = format!(
            "{} 0\n{}\n{}\n{} 0\n",
            super::DUMP_STATUS,
            super::OUTPUT_MARKER,
            payload,
            super::READ_STATUS
        );
        let (_, received) = super::split_output(&output).unwrap();
        assert_eq!(received, payload);
    }

    #[test]
    fn empty_tree_renders_an_empty_root_and_has_no_selection() {
        let value = json!({});
        let roots = select(std::slice::from_ref(&value), Mode::Full, 0, None);
        assert_eq!(super::render(&roots[0]), "[]");
        assert!(select(&[value], Mode::Simplified, 0, Some("anything")).is_empty());
    }

    #[test]
    fn window_scope_rejects_a_window_id_combined_with_all_windows() {
        assert_eq!(
            super::WindowScope::new(None, false).unwrap(),
            super::WindowScope::Focus
        );
        assert_eq!(
            super::WindowScope::new(Some(7), false).unwrap(),
            super::WindowScope::Window(7)
        );
        assert_eq!(
            super::WindowScope::new(None, true).unwrap(),
            super::WindowScope::All
        );
        assert!(
            super::WindowScope::new(Some(7), true)
                .unwrap_err()
                .to_string()
                .contains("cannot be used together")
        );
    }

    #[test]
    fn render_all_keeps_the_single_tree_shape_and_joins_several_trees() {
        let one = normalized(&json!({ "attributes": { "id": "a", "type": "Text" } }));
        let other = normalized(&json!({ "attributes": { "id": "b", "type": "Text" } }));
        assert_eq!(
            super::render_all(std::slice::from_ref(&one)),
            super::render(&one)
        );
        assert_eq!(super::render_all(&[one, other]), "Text#a []\nText#b []");
    }

    #[test]
    fn layout_rendering_keeps_non_ascii_text_and_escapes_control_characters() {
        let value = json!({
            "attributes": {
                "type": "Text",
                "originalText": "提交\n完成 🚀"
            }
        });
        assert_eq!(
            super::render(&normalized(&value)),
            "Text [] \"提交\\n完成 🚀\""
        );
    }
}
