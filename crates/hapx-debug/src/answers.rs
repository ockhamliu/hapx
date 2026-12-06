// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Turning protocol answers into comparable, order-stable values.
//!
//! The LSP leaves a few result collections explicitly unordered: reference
//! locations, definition targets, and workspace symbols. For those methods the
//! answer is sorted by a stable key before comparison; duplicates are kept (a
//! dropped candidate must not compare equal) and everything else is preserved.
//!
//! Everything else keeps its protocol order, including completion items (where
//! `sortText`/`filterText`/`detail`/`data` and `isIncomplete` are meaningful),
//! document symbols (document order), hover contents and diagnostics. `null`
//! and `[]` are different answers and stay different. A full diagnostic
//! report omits its server-local cache token from the comparison.
//!
//! This is a reimplementation of the pure normalization contract used by the
//! repository's oracle tests (`crates/arkts/test-support/src/answers.rs`,
//! "sort the unordered, preserve the rest"); that crate is deliberately not a
//! dependency here.

use serde::Serialize;
use serde_json::Value;

/// Methods whose result arrays are unordered sets.
pub fn is_unordered(method: &str) -> bool {
    matches!(
        method,
        "textDocument/references" | "textDocument/definition" | "workspace/symbol"
    )
}

/// Normalize an answer for normalized comparison.
pub fn normalize(method: &str, value: &Value) -> Value {
    let value = &canonical_target_uris(method, value);
    if method == "textDocument/diagnostic"
        && value.get("kind").and_then(Value::as_str) == Some("full")
        && value.get("items").is_some_and(Value::is_array)
        && value.get("resultId").is_some_and(Value::is_string)
    {
        let mut normalized = value.clone();
        if let Some(report) = normalized.as_object_mut() {
            report.remove("resultId");
        }
        return normalized;
    }
    if !is_unordered(method) {
        return value.clone();
    }
    match value {
        Value::Array(items) => {
            let mut items = items.clone();
            items.sort_by_key(unordered_key);
            Value::Array(items)
        }
        other => other.clone(),
    }
}

/// Canonicalize the file targets of an unordered navigation answer.
///
/// A target URI may spell one file several ways: percent escapes (`%40` for
/// `@`), a packaging symlink (`oh_modules/@ohos/x`) versus the `.ohpm` store it
/// points into, or a `#L` fragment some answers append. Those are one
/// declaration, so the comparison keys on the resolved file rather than the
/// spelling. Raw answers are untouched; the normalized view is the only value
/// this rewrites, which keeps the original evidence readable next to it.
///
/// Only `file:` targets (or a bare path) are touched: a non-file scheme names
/// no path this process can resolve and is kept verbatim.
fn canonical_target_uris(method: &str, value: &Value) -> Value {
    if !matches!(
        method,
        "textDocument/references" | "textDocument/definition"
    ) {
        return value.clone();
    }
    let mut value = value.clone();
    canonicalize_in_place(&mut value);
    value
}

fn canonicalize_in_place(value: &mut Value) {
    match value {
        Value::Array(items) => {
            for item in items {
                canonicalize_in_place(item);
            }
        }
        Value::Object(object) => {
            for key in ["uri", "targetUri"] {
                if let Some(Value::String(uri)) = object.get(key) {
                    let canonical = canonical_target_uri(uri);
                    object.insert(key.to_owned(), Value::String(canonical));
                }
            }
            if let Some(Value::String(uri)) = object.get("location") {
                let canonical = canonical_target_uri(uri);
                object.insert("location".to_owned(), Value::String(canonical));
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

/// Whether `raw` starts with a URI scheme other than `file` (a Windows drive
/// letter is a path, not a scheme).
fn other_scheme(raw: &str) -> bool {
    let Some(colon) = raw.find(':') else {
        return false;
    };
    let scheme = &raw[..colon];
    let mut characters = scheme.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && characters.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
        && !(scheme.len() == 1 && raw[colon + 1..].starts_with(['/', '\\']))
}

/// The resolved spelling of one target URI (see [`canonical_target_uris`]).
fn canonical_target_uri(raw: &str) -> String {
    let without_fragment = raw.split_once('#').map_or(raw, |(head, _)| head);
    let decoded = match without_fragment.strip_prefix("file://") {
        Some(rest) => percent_decode(rest),
        None if other_scheme(without_fragment) => return without_fragment.to_owned(),
        None => percent_decode(without_fragment),
    };
    let path = std::fs::canonicalize(&decoded)
        .ok()
        .and_then(|path| path.into_os_string().into_string().ok())
        .unwrap_or(decoded);
    let path = path.strip_prefix(r"\\?\").unwrap_or(&path);
    let mut uri = path.replace('\\', "/");
    if !uri.starts_with('/') {
        uri.insert(0, '/');
    }
    format!("file://{uri}")
}

/// A stable sort key for one unordered result entry.
///
/// The canonical serialization is the final tiebreaker, so two entries that
/// are equal under the structural key still have a deterministic order (and
/// both remain present).
fn unordered_key(value: &Value) -> (String, String, u32, u32, u32, u32, String) {
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let uri = string_at(value, "/uri")
        .or_else(|| string_at(value, "/location/uri"))
        .or_else(|| string_at(value, "/targetUri"))
        .or_else(|| match value.get("location") {
            Some(Value::String(uri)) => Some(uri.clone()),
            _ => None,
        })
        .unwrap_or_default();
    let range = value
        .get("range")
        .or_else(|| {
            value
                .get("location")
                .and_then(|location| location.get("range"))
        })
        .or_else(|| value.get("targetSelectionRange"))
        .or_else(|| value.get("targetRange"));
    let start = range.and_then(|range| range.get("start"));
    let end = range.and_then(|range| range.get("end"));
    (
        name,
        uri,
        number_at(start, "line"),
        number_at(start, "character"),
        number_at(end, "line"),
        number_at(end, "character"),
        super::plan::canonical_json(value),
    )
}

fn string_at(value: &Value, pointer: &str) -> Option<String> {
    value.pointer(pointer)?.as_str().map(str::to_owned)
}

fn number_at(value: Option<&Value>, key: &str) -> u32 {
    value
        .and_then(|value| value.get(key))
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or(0)
}

/// Whether the answer is a protocol-empty answer (`null` or `[]`).
pub fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Array(items) => items.is_empty(),
        _ => false,
    }
}

/// Whether a completed answer carries no substantive result for `method`.
///
/// Empty is a valid completed answer, not an error and not an unsupported case:
/// it is counted as `emptyAnswer` and excluded from latency/performance
/// samples. Method-specific wrappers (`CompletionList.items`,
/// `DocumentDiagnosticReport.items`) are unwrapped so an empty wrapper is empty
/// too.
pub fn is_empty_answer(method: &str, value: &Value) -> bool {
    if is_empty(value) {
        return true;
    }
    let Value::Object(object) = value else {
        return false;
    };
    match method {
        "textDocument/completion" => object
            .get("items")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty),
        "textDocument/diagnostic" => {
            if object.get("kind").and_then(Value::as_str) == Some("unchanged") {
                return true;
            }
            object
                .get("items")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty)
        }
        "textDocument/documentSymbol" | "workspace/symbol" => object.is_empty(),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Semantic views
//
// The raw and normalized views above answer "are the two answers the same
// value (modulo protocol ordering)?". They do not answer "do the two answers
// mean the same thing?". The views below project one method's answer onto the
// identity of its targets or onto its user-visible content, so a surviving
// difference can be classified as representation, toolchain/configuration or a
// substantive gap.
//
// These functions are pure and only read the documented answer shape. They
// never replace the raw answer: the adjudicator records the projection beside
// the original value, and the recorded `result`/`officialResult` fields stay
// untouched.
// ---------------------------------------------------------------------------

/// Version of the method semantic projection contract.
///
/// Any observable change to the projections below (what counts as empty, how a
/// URI is canonicalized, which fields form an identity) bumps this string; a
/// report records it so an adjudication can be traced back to the rules that
/// produced it.
pub const SEMANTIC_VERSION: &str = "method-semantic-views-v2";

/// A zero-based protocol position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Position {
    pub line: u32,
    pub character: u32,
}

/// A zero-based protocol range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Range {
    pub start: Position,
    pub end: Position,
}

impl Range {
    pub fn is_empty(self) -> bool {
        self.start == self.end
    }
}

/// The installation tier a file reference points into.
///
/// Only `Project` files belong to the frozen project snapshot. The other tiers
/// are vendor/toolchain installations; two servers can legitimately refer to
/// the same declaration through different installations (or resolve it in
/// different libraries), which is a configuration difference rather than a
/// missing product feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FileTier {
    Project,
    TypeScriptLib,
    SdkEts,
    NodeModules,
    AceServer,
    Toolchain,
    /// A non-`file` URI or a path outside every known installation.
    External,
}

/// A file reference canonicalized for identity comparison.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct CanonicalFile {
    /// Percent-decoded path, with the project root stripped when it matches.
    pub path: String,
    pub tier: FileTier,
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = char::from(bytes[index + 1]).to_digit(16);
            let low = char::from(bytes[index + 2]).to_digit(16);
            if let (Some(high), Some(low)) = (high, low) {
                decoded.push((high * 16 + low) as u8);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn tier_of(path: &str) -> FileTier {
    let haystack = if path.starts_with('/') {
        std::borrow::Cow::Borrowed(path)
    } else {
        std::borrow::Cow::Owned(format!("/{path}"))
    };
    if haystack.contains("/node_modules/typescript/lib/") {
        FileTier::TypeScriptLib
    } else if haystack.contains("/node_modules/") {
        FileTier::NodeModules
    } else if haystack.contains("/openharmony/ets/") || haystack.contains("/hms/ets/") {
        FileTier::SdkEts
    } else if haystack.contains("/ace-server/") {
        FileTier::AceServer
    } else if haystack.contains("/hapx/toolchains/") || haystack.contains("/DevEco-Studio") {
        FileTier::Toolchain
    } else {
        FileTier::Project
    }
}

/// Canonicalize one file URI or path.
///
/// A `file:` URI is percent-decoded (`%40` -> `@`, `%20` -> space); a path that
/// lies below `project_root` is made root-relative so the same file has one
/// identity on both sides. The canonical value is not a claim that the file is
/// readable or exists.
pub fn canonical_file(raw: &str, project_root: Option<&str>) -> Option<CanonicalFile> {
    if raw.is_empty() {
        return None;
    }
    // A URI fragment (`file:///a.ts#L3`) is not part of the path; strip it
    // before percent decoding so an escaped `%23` stays a path byte.
    let raw = raw.split_once('#').map_or(raw, |(head, _)| head);
    let decoded = if let Some(rest) = raw.strip_prefix("file://") {
        percent_decode(rest)
    } else if let Some(scheme_end) = raw.find("://") {
        if !raw[..scheme_end].eq_ignore_ascii_case("file") {
            return Some(CanonicalFile {
                path: raw.to_owned(),
                tier: FileTier::External,
            });
        }
        percent_decode(&raw[scheme_end + 3..])
    } else {
        percent_decode(raw)
    };
    // A packaging symlink (`oh_modules/@ohos/x`) and its store path are one
    // file; resolve when the path exists, and keep the spelling otherwise so a
    // fixture under a synthetic root still compares.
    let decoded = std::fs::canonicalize(&decoded)
        .ok()
        .and_then(|path| path.into_os_string().into_string().ok())
        .unwrap_or(decoded);
    let tier = tier_of(&decoded);
    let path = project_root
        .filter(|root| !root.is_empty())
        .and_then(|root| {
            let root = root.trim_end_matches('/');
            let rest = decoded.strip_prefix(root)?;
            Some(rest.strip_prefix('/').unwrap_or(rest).to_owned())
        })
        .unwrap_or_else(|| decoded.trim_start_matches("./").to_owned());
    Some(CanonicalFile { path, tier })
}

/// The installation-independent identity of a vendor file.
///
/// Used only to explain a difference as two installations of the same library;
/// returning `None` means the path belongs to no known installation, so it
/// cannot be explained as a toolchain copy.
pub fn toolchain_relative(file: &CanonicalFile) -> Option<(FileTier, String)> {
    const MARKERS: &[(&str, FileTier)] = &[
        ("/node_modules/typescript/lib/", FileTier::TypeScriptLib),
        ("node_modules/typescript/lib/", FileTier::TypeScriptLib),
        ("/node_modules/", FileTier::NodeModules),
        ("node_modules/", FileTier::NodeModules),
        ("/openharmony/ets/", FileTier::SdkEts),
        ("openharmony/ets/", FileTier::SdkEts),
        ("/hms/ets/", FileTier::SdkEts),
        ("hms/ets/", FileTier::SdkEts),
        ("/ace-server/", FileTier::AceServer),
        ("ace-server/", FileTier::AceServer),
    ];
    let path = &file.path;
    for (marker, tier) in MARKERS {
        if let Some(start) = path.find(marker) {
            return Some((*tier, path[start + marker.len()..].to_owned()));
        }
    }
    for prefix in ["/hapx/toolchains/", "hapx/toolchains/"] {
        if let Some(start) = path.find(prefix) {
            let rest = &path[start + prefix.len()..];
            let rest = rest.find("/ide/").map_or(rest, |index| &rest[index + 5..]);
            return Some((FileTier::Toolchain, rest.to_owned()));
        }
    }
    if let Some(start) = path.find("/DevEco-Studio") {
        let rest = &path[start..];
        let rest = rest
            .find("/Contents/")
            .map_or(rest, |index| &rest[index + 10..]);
        return Some((FileTier::Toolchain, rest.to_owned()));
    }
    None
}

/// Parse one protocol position object.
pub fn parse_position(value: &Value) -> Option<Position> {
    let object = value.as_object()?;
    let line = u32::try_from(object.get("line")?.as_u64()?).ok()?;
    let character = u32::try_from(object.get("character")?.as_u64()?).ok()?;
    Some(Position { line, character })
}

/// Parse one protocol range object.
pub fn parse_range(value: &Value) -> Option<Range> {
    let object = value.as_object()?;
    Some(Range {
        start: parse_position(object.get("start")?)?,
        end: parse_position(object.get("end")?)?,
    })
}

/// The wire shape a definition answer used for one target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocationWire {
    Location,
    LocationLink,
}

/// One flattened definition/reference target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub file: CanonicalFile,
    pub range: Option<Range>,
    pub wire: LocationWire,
}

impl Target {
    /// The target identity used for set comparison: `(file, start)`.
    ///
    /// A missing range still identifies the file target; a different range end
    /// does not change the identity, which keeps `Location`/`LocationLink` and
    /// zero-width/declaration-range shapes out of the target-set comparison.
    pub fn identity(&self) -> (String, Option<Position>) {
        (self.file.path.clone(), self.range.map(|range| range.start))
    }
}

fn target_from_object(object: &Value, project_root: Option<&str>) -> Option<Target> {
    let uri = object
        .get("uri")
        .or_else(|| object.get("targetUri"))
        .and_then(Value::as_str)?;
    let file = canonical_file(uri, project_root)?;
    let range = object
        .get("targetSelectionRange")
        .or_else(|| object.get("range"))
        .or_else(|| object.get("targetRange"))
        .and_then(parse_range);
    let wire = if object.get("targetUri").is_some() {
        LocationWire::LocationLink
    } else {
        LocationWire::Location
    };
    Some(Target { file, range, wire })
}

/// Flatten a definition/reference answer into comparable targets.
///
/// Both `Location` and `LocationLink` are accepted, an answer may be a single
/// object or an array, and `location` may itself be a URI string. Unknown
/// entries are skipped rather than guessed: an unreadable entry must not
/// silently become a target.
pub fn targets(value: &Value, project_root: Option<&str>) -> Vec<Target> {
    let entries: Vec<&Value> = match value {
        Value::Null => Vec::new(),
        Value::Array(items) => items.iter().collect(),
        other => vec![other],
    };
    let mut targets = Vec::new();
    for entry in entries {
        if entry.is_null() {
            continue;
        }
        if let Some(location) = entry.get("location") {
            match location {
                Value::String(uri) => {
                    if let Some(file) = canonical_file(uri, project_root) {
                        targets.push(Target {
                            file,
                            range: None,
                            wire: LocationWire::Location,
                        });
                    }
                }
                Value::Object(_) => {
                    if let Some(target) = target_from_object(location, project_root) {
                        targets.push(target);
                    }
                }
                _ => {}
            }
        } else if let Some(target) = target_from_object(entry, project_root) {
            targets.push(target);
        }
    }
    targets
}

/// One hover answer projected onto code, documentation and tags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoverView {
    pub empty: bool,
    /// The empty shape (`null`, `array`, `contents-array`, `no-contents`).
    pub empty_form: &'static str,
    pub code: String,
    pub documentation: String,
    /// The vendor payload's document blocks, before they are joined for the
    /// textual view. Empty for a native answer.
    pub documents: Vec<String>,
    pub tags: Vec<String>,
    /// Documentation links in source order, with label and destination kept
    /// separate so link-target differences are not hidden by body folding.
    pub links: Vec<HoverLink>,
    /// Values of native's separate `type: …` annotation lines.
    pub type_values: Vec<String>,
    pub location_notes: u64,
    pub type_notes: u64,
    /// Whether `plainttext`|`markdown` content carried a vendor JSON envelope.
    pub vendor: bool,
}

/// One documentation link projected for semantic comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoverLink {
    pub label: String,
    pub target: String,
}

impl HoverView {
    /// The code view after folding a native declaration's separate inferred
    /// type line back into its headline. The raw response keeps the `type:`
    /// line for editors that consume the existing native rendering.
    pub fn comparable_code(&self) -> String {
        if self.type_values.len() != 1 || self.code.contains(": ") || self.code.contains("):") {
            return self.code.clone();
        }
        let scalar = self.code.starts_with("let ")
            || self.code.starts_with("const ")
            || self.code.starts_with("var ")
            || self.code.starts_with("(parameter) ");
        if scalar {
            format!("{}: {}", self.code, self.type_values[0])
        } else {
            self.code.clone()
        }
    }
}

/// Decode the HTML entities a vendor hover wraps its markdown in.
///
/// The vendor escapes code (`=>` becomes `&gt;`); both sides must be compared
/// after decoding, otherwise every signature containing an operator differs.
pub fn html_unescape(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('&') {
        output.push_str(&rest[..start]);
        rest = &rest[start..];
        let Some(end) = rest[..rest.len().min(12)].find(';') else {
            output.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "" => Some('\''),
            _ => entity
                .strip_prefix('#')
                .and_then(|number| {
                    number
                        .strip_prefix('x')
                        .or_else(|| number.strip_prefix('X'))
                        .map_or_else(
                            || number.parse::<u32>().ok(),
                            |hex| u32::from_str_radix(hex, 16).ok(),
                        )
                })
                .and_then(char::from_u32),
        };
        match decoded {
            Some(character) => {
                output.push(character);
                rest = &rest[end + 1..];
            }
            None => {
                output.push('&');
                rest = &rest[1..];
            }
        }
    }
    output.push_str(rest);
    output
}

pub(crate) fn collapse_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Fold the two documented spellings of the same documentation link.
///
/// The vendor payload keeps the author's `{@link …}` tags. Native rendering
/// turns a resolved link into `[label](destination)` and an unresolved one into
/// its label. JSDoc also documents the adjacent `[label]{@link target}` form.
/// The body projection keeps the reader-facing label; the accompanying link
/// projection retains the destination.
fn normalize_hover_links(input: &str) -> String {
    normalize_hover_links_with_boundaries(input, false)
}

const HOVER_LINK_BOUNDARY: char = '\u{E000}';

fn normalize_hover_links_with_boundaries(input: &str, mark_boundaries: bool) -> String {
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while cursor < input.len() {
        if input.as_bytes().get(cursor) == Some(&b'[')
            && let Some(link) = markdown_or_adjacent_jsdoc_link(input, cursor)
        {
            output.push_str(&link.label);
            if mark_boundaries {
                output.push(HOVER_LINK_BOUNDARY);
            }
            cursor = link.next;
            continue;
        }
        if let Some(link) = jsdoc_link(input, cursor) {
            output.push_str(&link.label);
            if mark_boundaries {
                output.push(HOVER_LINK_BOUNDARY);
            }
            cursor = link.next;
            continue;
        }
        let character = input[cursor..]
            .chars()
            .next()
            .expect("cursor is below the input length");
        output.push(character);
        cursor += character.len_utf8();
    }
    output
}

struct ParsedHoverLink {
    label: String,
    target: String,
    next: usize,
}

/// A Markdown link or JSDoc's adjacent `[label]{@link target}` spelling.
fn markdown_or_adjacent_jsdoc_link(input: &str, start: usize) -> Option<ParsedHoverLink> {
    if start > 0 && input.as_bytes().get(start - 1) == Some(&b'!') {
        return None;
    }
    let label_end = delimited_end(input, start, b'[', b']')?;
    let label = markdown_label(&input[start + 1..label_end]);
    let mut next = label_end + 1;
    if matches!(input.as_bytes().get(next), Some(b'[')) {
        next = delimited_end(input, next, b'[', b']')? + 1;
    }
    if input.as_bytes().get(next) == Some(&b'(') {
        let destination_end = delimited_end(input, next, b'(', b')')?;
        return Some(ParsedHoverLink {
            label,
            target: input.get(next + 1..destination_end)?.to_owned(),
            next: destination_end + 1,
        });
    }
    jsdoc_link(input, next).map(|link| ParsedHoverLink { label, ..link })
}

/// One `{@link …}`, `{@linkcode …}` or `{@linkplain …}` tag.
fn jsdoc_link(input: &str, start: usize) -> Option<ParsedHoverLink> {
    let rest = input.get(start..)?;
    if !rest.starts_with("{@") {
        return None;
    }
    let end = input.get(start + 2..)?.find('}')? + start + 2;
    let tag = input.get(start + 2..end)?;
    let (name, body) = tag.split_once(char::is_whitespace)?;
    if !matches!(
        name.to_ascii_lowercase().as_str(),
        "link" | "linkcode" | "linkplain"
    ) {
        return None;
    }
    let (target, label) = split_jsdoc_link(body);
    Some(ParsedHoverLink {
        label,
        target: target.to_owned(),
        next: end + 1,
    })
}

/// Split a JSDoc link body into its target and reader-facing label.
fn split_jsdoc_link(body: &str) -> (&str, String) {
    let body = body.trim();
    let mut round = 0usize;
    let mut square = 0usize;
    let mut angle = 0usize;
    for (at, character) in body.char_indices() {
        match character {
            '(' => round += 1,
            ')' => round = round.saturating_sub(1),
            '[' => square += 1,
            ']' => square = square.saturating_sub(1),
            '<' => angle += 1,
            '>' => angle = angle.saturating_sub(1),
            '|' if round == 0 && square == 0 && angle == 0 => {
                return (&body[..at], markdown_label(body[at + 1..].trim()));
            }
            character if character.is_whitespace() && round == 0 && square == 0 && angle == 0 => {
                return (&body[..at], markdown_label(body[at..].trim()));
            }
            _ => {}
        }
    }
    let label = body
        .rsplit_once(['#', '~', ':', '.', '/'])
        .map_or(body, |(_, symbol)| symbol)
        .trim_matches('"')
        .to_owned();
    (body, label)
}

/// The byte after the matching delimiter, honoring backslash escapes.
fn delimited_end(input: &str, start: usize, open: u8, close: u8) -> Option<usize> {
    if input.as_bytes().get(start) != Some(&open) {
        return None;
    }
    let mut depth = 1usize;
    let mut escaped = false;
    for (index, byte) in input.as_bytes().iter().enumerate().skip(start + 1) {
        if escaped {
            escaped = false;
        } else if *byte == b'\\' {
            escaped = true;
        } else if *byte == open {
            depth += 1;
        } else if *byte == close {
            depth -= 1;
            if depth == 0 {
                return Some(index);
            }
        }
    }
    None
}

/// A Markdown link label as a reader sees it, with CommonMark escapes folded.
fn markdown_label(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut escaped = false;
    for character in input.chars() {
        if escaped {
            output.push(character);
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else {
            output.push(character);
        }
    }
    if escaped {
        output.push('\\');
    }
    output
}

fn extract_hover_links(input: &str) -> Vec<HoverLink> {
    let mut links = Vec::new();
    let mut cursor = 0usize;
    while cursor < input.len() {
        let parsed = if input.as_bytes().get(cursor) == Some(&b'[') {
            markdown_or_adjacent_jsdoc_link(input, cursor)
        } else {
            jsdoc_link(input, cursor)
        };
        if let Some(link) = parsed {
            links.push(HoverLink {
                label: markdown_label(&link.label),
                target: link.target,
            });
            cursor = link.next;
        } else {
            cursor += input[cursor..]
                .chars()
                .next()
                .expect("cursor is below the input length")
                .len_utf8();
        }
    }
    links
}

/// Split native markdown documentation into body and tag lines.
fn native_documentation(value: &str, view: &mut HoverView) {
    let mut body = Vec::new();
    // A rendered tag is one `@name value` line whose value may wrap, and the
    // tag block is the hover's last section: after the first `@` line every
    // remaining non-annotation line continues that tag. Keeping a continuation
    // in the body would both invent documentation text and lose it from the
    // tag that owns it.
    let mut in_tags = false;
    for line in value.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("declared at line ") {
            view.location_notes += 1;
            in_tags = false;
        } else if let Some(ty) = trimmed.strip_prefix("type: ") {
            view.type_notes += 1;
            view.type_values.push(ty.to_owned());
            in_tags = false;
        } else if trimmed.starts_with('@') {
            view.tags.push(trimmed.to_owned());
            in_tags = true;
        } else if in_tags {
            // A blank line separates two rendered documents. The next block
            // starts with its own body, so a continuation can only follow the
            // tag immediately.
            if trimmed.is_empty() {
                in_tags = false;
            } else if let Some(tag) = view.tags.last_mut() {
                tag.push('\n');
                tag.push_str(trimmed);
            }
        } else {
            body.push(line);
        }
    }
    view.documentation = body.join("\n");
}

/// Extract the first fenced code block of a markdown hover.
fn markdown_parts(value: &str) -> (Option<String>, String) {
    let Some(open) = value.find("```") else {
        return (None, value.to_owned());
    };
    let after_open = &value[open + 3..];
    let Some(newline) = after_open.find('\n') else {
        return (None, value.to_owned());
    };
    let code_start = open + 3 + newline + 1;
    let Some(close) = value[code_start..].find("```") else {
        return (None, value.to_owned());
    };
    let code = value[code_start..code_start + close].trim().to_owned();
    let before = &value[..open];
    let after = &value[code_start + close + 3..];
    (Some(code), format!("{before}{after}"))
}

fn vendor_hover(value: &Value, view: &mut HoverView) {
    let Some(info) = value.get("info").and_then(Value::as_array) else {
        view.documentation = html_unescape(value.as_str().unwrap_or_default());
        return;
    };
    view.vendor = true;
    let mut code_parts = Vec::new();
    let mut documents = Vec::new();
    for entry in info {
        if let Some(text) = entry
            .get("code")
            .and_then(|code| code.get("value"))
            .and_then(Value::as_str)
        {
            code_parts.push(html_unescape(text).trim().to_owned());
        }
        if let Some(data) = entry.get("data").and_then(Value::as_array) {
            for item in data {
                if let Some(document) = item.get("document").and_then(Value::as_str) {
                    documents.push(html_unescape(document));
                }
                if let Some(tags) = item.get("tags").and_then(Value::as_array) {
                    for tag in tags {
                        if let Some(tag) = tag.as_str() {
                            let tag = html_unescape(tag);
                            let tag = tag.trim();
                            if !tag.is_empty() {
                                view.tags.push(tag.to_owned());
                            }
                        }
                    }
                }
            }
        }
    }
    view.code = code_parts.join("\n").trim().to_owned();
    view.documentation = documents.join("\n");
    view.documents = documents;
}

/// Project a hover answer onto `(code, documentation, tags)`.
///
/// The official server wraps its payload as
/// `{"contents":{"kind":"plaintext","value":"{\"info\":[...],\"data\":[...]}"}}`;
/// native answers are markdown with a fenced code block. Both are reduced to
/// the same three fields. Native-only annotation lines (`declared at line ...`,
/// `type: ...`) are counted and removed: they are the measured server's own
/// rendering, not vendor documentation.
pub fn hover_view(value: &Value) -> HoverView {
    let mut view = HoverView {
        empty: false,
        empty_form: "contents",
        code: String::new(),
        documentation: String::new(),
        documents: Vec::new(),
        tags: Vec::new(),
        links: Vec::new(),
        type_values: Vec::new(),
        location_notes: 0,
        type_notes: 0,
        vendor: false,
    };
    let contents = match value {
        Value::Null => {
            view.empty = true;
            view.empty_form = "null";
            return view;
        }
        Value::Array(items) => {
            if items.is_empty() {
                view.empty = true;
                view.empty_form = "array";
                return view;
            }
            for item in items {
                let text = match item {
                    Value::String(text) => text.clone(),
                    Value::Object(object) => object
                        .get("value")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    _ => continue,
                };
                view.documentation.push_str(&html_unescape(&text));
            }
            native_documentation(&view.documentation.clone(), &mut view);
            return view;
        }
        Value::Object(object) => match object.get("contents") {
            Some(contents) => contents,
            None => {
                view.empty = true;
                view.empty_form = "no-contents";
                return view;
            }
        },
        _ => {
            view.empty = true;
            view.empty_form = "other";
            return view;
        }
    };
    match contents {
        Value::Null => {
            view.empty = true;
            view.empty_form = "null-contents";
        }
        Value::Array(items) => {
            if items.is_empty() {
                view.empty = true;
                view.empty_form = "contents-array";
                return view;
            }
            for item in items {
                let text = match item {
                    Value::String(text) => Some(text.as_str()),
                    Value::Object(object) => object.get("value").and_then(Value::as_str),
                    _ => None,
                };
                if let Some(text) = text {
                    view.documentation.push_str(&html_unescape(text));
                }
            }
            native_documentation(&view.documentation.clone(), &mut view);
        }
        Value::String(text) => {
            view.documentation = html_unescape(text);
        }
        Value::Object(object) => {
            let kind = object.get("kind").and_then(Value::as_str).unwrap_or("");
            let text = object
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match kind {
                "plaintext" => {
                    let parsed = serde_json::from_str::<Value>(text).ok();
                    match parsed {
                        Some(parsed) if parsed.get("info").is_some() => {
                            vendor_hover(&parsed, &mut view)
                        }
                        _ => view.documentation = html_unescape(text),
                    }
                }
                "markdown" => {
                    let (code, rest) = markdown_parts(text);
                    view.code = code.unwrap_or_default();
                    native_documentation(&rest, &mut view);
                }
                _ => {
                    view.documentation = html_unescape(text);
                }
            }
        }
        _ => {
            view.empty = true;
            view.empty_form = "other";
        }
    }
    view.documentation = view.documentation.trim().to_owned();
    let mut linked = view.documentation.clone();
    for tag in &view.tags {
        linked.push('\n');
        linked.push_str(tag);
    }
    view.links = extract_hover_links(&linked);
    view
}

/// Normalize two hover documentation/tag projections for comparison.
///
/// Documentation and tags are compared with whitespace folded and equivalent
/// JSDoc/Markdown link spellings projected to their reader-facing labels. The
/// caller decides whether a subset or a different tag set is representational
/// or substantive.
pub fn hover_body_equal(left: &str, right: &str) -> bool {
    collapse_whitespace(&normalize_hover_links(left))
        == collapse_whitespace(&normalize_hover_links(right))
}

/// Whether two bodies differ only because the vendor payload repeats one
/// documentation block verbatim. The vendor keeps `data[]` as separate
/// documents; comparing the deduplicated blocks is the representation-free
/// form of the same reader-facing text.
pub fn hover_body_equal_ignoring_duplicate_documents(
    hapx: &HoverView,
    official: &HoverView,
) -> bool {
    fn dedup(documents: &[String]) -> String {
        let mut seen = std::collections::BTreeSet::new();
        documents
            .iter()
            .map(|document| document.trim())
            .filter(|document| !document.is_empty())
            .filter(|document| seen.insert(*document))
            .collect::<Vec<_>>()
            .join("\n\n")
    }
    let official = if official.documents.is_empty() {
        official.documentation.clone()
    } else {
        dedup(&official.documents)
    };
    let hapx = if hapx.documents.is_empty() {
        hapx.documentation.clone()
    } else {
        dedup(&hapx.documents)
    };
    collapse_whitespace(&normalize_hover_links(&hapx))
        == collapse_whitespace(&normalize_hover_links(&official))
}

/// Whether two bodies differ only by repeated documentation paragraphs. The
/// SDK repeats one paragraph across versioned blocks; both projections render
/// the same reader-facing text, one with the repetition and one without.
pub fn hover_body_equal_ignoring_duplicate_paragraphs(left: &str, right: &str) -> bool {
    fn normalize_paragraph(paragraph: &str) -> String {
        let mut sentences = std::collections::BTreeSet::new();
        paragraph
            .split_inclusive(['.', '。'])
            .map(|sentence| sentence.trim().trim_end_matches(['.', '。']).trim())
            .filter(|sentence| !sentence.is_empty())
            .filter(|sentence| sentences.insert(*sentence))
            .collect::<Vec<_>>()
            .join(". ")
    }
    fn collapse(input: &str) -> String {
        let mut seen = std::collections::BTreeSet::new();
        input
            .split("\n\n")
            .map(normalize_paragraph)
            .filter(|paragraph| !paragraph.is_empty())
            .filter(|paragraph| seen.insert(paragraph.clone()))
            .collect::<Vec<_>>()
            .join("\n\n")
    }
    collapse(left) == collapse(right)
}

/// Remove fenced code blocks from a body. Native hover can come as a
/// `contents` array, which does not go through `markdown_parts`; the code
/// block is still a separate dimension from the prose.
fn strip_fenced_code(input: &str) -> String {
    let mut output = input.to_owned();
    while let Some(open) = output.find("```") {
        let after = open + 3;
        let Some(close) = output[after..].find("```") else {
            output.truncate(open);
            break;
        };
        output.replace_range(open..after + close + 3, "");
    }
    output
}

/// Drop native projection lines that are not documentation: tag lines and
/// the `declared at`/`type:` annotations. The normal markdown path removes
/// these already; the `contents` array path does not.
fn strip_projection_lines(input: &str) -> String {
    input
        .lines()
        .filter(|line| {
            let line = line.trim_start();
            !line.starts_with('@')
                && !line.starts_with("declared at ")
                && !line.starts_with("type: ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether two bodies differ only in code-fence escaping. The vendor keeps
/// the author's escaped backticks (`\``) where native Markdown renders a
/// fence; the content is identical once the escape is removed.
pub fn hover_body_equal_ignoring_code_escapes(left: &str, right: &str) -> bool {
    fn unescape(input: &str) -> String {
        input.replace("\\`", "`")
    }
    let left = strip_projection_lines(&strip_fenced_code(&html_unescape(&unescape(left))));
    let right = strip_projection_lines(&strip_fenced_code(&html_unescape(&unescape(right))));
    collapse_whitespace(&normalize_hover_links(&left))
        == collapse_whitespace(&normalize_hover_links(&right))
}

/// Drop unresolved symbol spellings (`image.ImageSource#supportedFormats`)
/// that a native body leaves as plain text where the vendor renders a label.
fn strip_bare_symbols(input: &str) -> String {
    input
        .split_whitespace()
        .filter(|token| {
            !token.contains('#')
                || !token.chars().all(|character| {
                    character.is_alphanumeric() || matches!(character, '#' | '.' | '_' | '-')
                })
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether two bodies differ only in link text and tag lines. Some native
/// projections leave the tag block inside the body; tags are compared as a
/// separate dimension, so this projection removes both before deciding
/// whether the prose itself is the same.
pub fn hover_body_equal_ignoring_link_text_and_tags(left: &str, right: &str) -> bool {
    fn prose(input: &str) -> String {
        let text = strip_projection_lines(&strip_fenced_code(&html_unescape(
            &input.replace("\\`", "`"),
        )));
        strip_bare_symbols(&strip_link_text(&text))
    }
    collapse_whitespace(&prose(left)) == collapse_whitespace(&prose(right))
}

/// Whether two bodies differ only in link text and the signatures a link
/// target may carry. Links are a separately compared dimension; a body that is
/// identical once those labels are removed has no prose difference.
pub fn hover_body_equal_ignoring_link_text(left: &str, right: &str) -> bool {
    collapse_whitespace(&strip_link_text(left)) == collapse_whitespace(&strip_link_text(right))
}

fn strip_link_text(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'{'
            && input
                .get(index..)
                .is_some_and(|rest| rest.starts_with("{@"))
            && let Some(end) = input[index + 2..].find('}')
        {
            index += 2 + end + 1;
            continue;
        }
        if bytes[index] == b'['
            && let Some(end) = delimited_end(input, index, b'[', b']')
        {
            index = end + 1;
            // A link's parenthesized signature (`(ratios: …)`) is part of
            // the link text, not the surrounding prose.
            let mut next = index;
            while bytes
                .get(next)
                .is_some_and(|byte| byte.is_ascii_whitespace() || *byte == b'>')
            {
                next += 1;
            }
            if bytes.get(next) == Some(&b'(')
                && let Some(end) = delimited_end(input, next, b'(', b')')
            {
                let signature = input.get(next + 1..end).unwrap_or_default();
                if signature.contains(':') || signature.contains('<') {
                    index = end + 1;
                }
            }
            continue;
        }
        let character = input[index..]
            .chars()
            .next()
            .expect("index is below length");
        output.push(character);
        index += character.len_utf8();
    }
    output
}

/// Normalize one hover tag for semantic set comparison.
pub fn normalize_hover_tag(tag: &str) -> String {
    let tag = normalize_hover_links_with_boundaries(tag, true);
    let tag = fold_hover_link_boundaries(&tag);
    let tag = collapse_whitespace(&tag);
    let lowercase = tag.to_ascii_lowercase();
    if matches!(
        lowercase.as_str(),
        "@returns"
            | "@type"
            | "@syscap"
            | "@crossplatform"
            | "@form"
            | "@atomicservice"
            | "@stagemodelonly"
            | "@systemapi"
            | "@faandstagemodel"
    ) || lowercase.starts_with("@type ")
        || lowercase.starts_with("@syscap ")
    {
        return String::new();
    }
    if lowercase.starts_with("@since") {
        return "@since".to_owned();
    }
    let tag = normalize_param_tag(&tag);
    strip_inline_since_ranges(&tag)
}

fn fold_hover_link_boundaries(input: &str) -> String {
    let marker = HOVER_LINK_BOUNDARY.to_string();
    let mut value = input.to_owned();
    for before in [" ", "\n", "\r", "\t"] {
        value = value.replace(&format!("{marker}{before}"), &marker);
        value = value.replace(&format!("{before}{marker}"), &marker);
    }
    value.replace(HOVER_LINK_BOUNDARY, "")
}

fn normalize_param_tag(tag: &str) -> String {
    let Some(rest) = tag.strip_prefix("@param ") else {
        return tag.to_owned();
    };
    let rest = rest.trim_start();
    let (name, after_name) = if let Some(optional) = rest.strip_prefix('[') {
        let Some(close) = optional.find(']') else {
            return tag.to_owned();
        };
        (&optional[..close], &optional[close + 1..])
    } else {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        (&rest[..end], &rest[end..])
    };
    if name.is_empty() {
        return tag.to_owned();
    }
    let description = after_name
        .trim_start()
        .trim_start_matches(['-', '—', ':'])
        .trim();
    if description.is_empty() {
        format!("@param {name}")
    } else {
        format!("@param {name} - {description}")
    }
}

fn strip_inline_since_ranges(tag: &str) -> String {
    let mut output = String::with_capacity(tag.len());
    let mut rest = tag;
    while let Some(start) = rest.to_ascii_lowercase().find("[since ") {
        output.push_str(&rest[..start]);
        let after = &rest[start..];
        let Some(close) = after.find(']') else {
            output.push_str(after);
            rest = "";
            break;
        };
        rest = &after[close + 1..];
    }
    output.push_str(rest);
    collapse_whitespace(output.trim())
}

/// Compare link labels and destinations after folding their two syntaxes.
///
/// A JSDoc symbol may pair with the declaration file native rendered only when
/// the symbol's module or declaration head exactly names that file's stem.
/// Prefixes and labels are not evidence, so an ambiguous pair remains a
/// difference instead of being normalized into an unrelated target.
pub fn hover_links_equal(left: &[HoverLink], right: &[HoverLink]) -> bool {
    hover_links_equal_with(left, right, hover_targets_equal)
}

/// [`hover_links_equal`] with a reader that proves an unresolved official
/// symbol spelling (`CommonMethod#borderRadius`) names the declaration the
/// native link points at in its file.
///
/// The file is the authority: the native link carries the declaration's own
/// line, so the official target is the same declaration exactly when that line
/// declares the target's member and the target's owner or module names the
/// file. A target that cannot be proven this way remains a difference.
pub fn hover_links_equal_resolved(left: &[HoverLink], right: &[HoverLink]) -> bool {
    hover_links_equal_with(left, right, |file, symbol| {
        hover_targets_equal(file, symbol) || resolved_targets_equal(file, symbol)
    })
}

fn hover_links_equal_with(
    left: &[HoverLink],
    right: &[HoverLink],
    equal: impl Fn(&str, &str) -> bool,
) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut used = vec![false; right.len()];
    for link in left {
        let Some(index) = right
            .iter()
            .enumerate()
            .find(|(index, candidate)| {
                !used[*index]
                    && link_labels_equal(link, candidate)
                    && equal(&link.target, &candidate.target)
            })
            .map(|(index, _)| index)
        else {
            return false;
        };
        used[index] = true;
    }
    true
}

/// Whether a resolved link set contains at least one pair whose target is
/// proven by reading a declaration. A set that differs only in URL wrapping
/// is not a spelling difference: without a declaration there is no evidence
/// that the two destinations name the same place.
pub fn hover_links_have_declaration_evidence(left: &[HoverLink], right: &[HoverLink]) -> bool {
    left.iter().any(|link| {
        right.iter().any(|candidate| {
            link_labels_equal(link, candidate)
                && match (hover_target(&link.target), hover_target(&candidate.target)) {
                    (TargetShape::File(file), TargetShape::Symbol(_)) => {
                        resolved_targets_equal(&file, &candidate.target)
                    }
                    (TargetShape::Symbol(_), TargetShape::File(file)) => {
                        resolved_targets_equal(&file, &link.target)
                    }
                    _ => false,
                }
        })
    })
}

/// Link text is presentation: an official target that writes its signature as
/// the label (`[onVisibleAreaChange](ratios: …)`) and a native member label
/// name the same member.
fn link_labels_equal(left: &HoverLink, right: &HoverLink) -> bool {
    if left.label == right.label {
        return true;
    }
    let signature = |label: &str| {
        let label = label.trim();
        label.starts_with('(') && label.ends_with(')')
    };
    let (member, other) = if signature(&left.label) {
        (target_member(&left.target), &right.label)
    } else if signature(&right.label) {
        (target_member(&right.target), &left.label)
    } else {
        return false;
    };
    member.is_some_and(|member| normalized_word(member) == normalized_word(other))
}

fn target_member(target: &str) -> Option<&str> {
    let target = target.split(['(', '<']).next().unwrap_or(target);
    let member = target.rsplit_once(['#', '~']).map_or_else(
        || target.rsplit(['.', ':']).next().unwrap_or(target),
        |(_, member)| member,
    );
    (!member.is_empty()).then_some(member)
}

/// Whether a native `file:…#L<line>` and an official symbol spelling name the
/// same declaration. The native line is read from disk; a missing file, a
/// missing line fragment, or a line that does not declare the symbol's member
/// is a difference, never an assumption.
fn resolved_targets_equal(left: &str, right: &str) -> bool {
    match (hover_target(left), hover_target(right)) {
        (TargetShape::File(file), TargetShape::Symbol(symbol))
        | (TargetShape::Symbol(symbol), TargetShape::File(file)) => {
            symbol_matches_declaration_line(&symbol, &file)
        }
        _ => false,
    }
}

/// The declaration a native `file:…#L<line>` link names, with the physical
/// file and the declaration's line span. The file is read from disk; a
/// missing file, a missing line, or a line that is a comment or a surrounding
/// statement is rejected rather than guessed.
struct NativeDeclaration {
    path: std::path::PathBuf,
    /// Zero-based inclusive line span, read from the source.
    start: usize,
    end: usize,
    line: String,
}

fn declaration_at(file: &str) -> Option<NativeDeclaration> {
    let (path, line) = file.split_once("#L")?;
    let line: usize = line.parse().ok()?;
    let path = canonical_file(path, None)?.path;
    let path = std::fs::canonicalize(path).ok()?;
    let text = std::fs::read_to_string(&path).ok()?;
    let lines: Vec<&str> = text.lines().collect();
    let index = line.checked_sub(1)?;
    let line_text = lines.get(index)?.trim().to_owned();
    if line_text.is_empty() || line_text.starts_with(['*', '/', '@']) {
        return None;
    }
    let mut start = index;
    while start > 0 {
        let previous = lines[start - 1].trim();
        if previous.is_empty()
            || previous.starts_with(['*', '/', '@'])
            || previous.ends_with(';')
            || previous.ends_with('{')
        {
            break;
        }
        start -= 1;
    }
    let mut end = index;
    while end + 1 < lines.len()
        && !lines[end].contains(['{', ';'])
        && !lines[end + 1].trim().is_empty()
        && !lines[end + 1].trim().starts_with(['*', '/', '@'])
    {
        end += 1;
    }
    Some(NativeDeclaration {
        path,
        start,
        end,
        line: line_text,
    })
}

/// Whether a source line is a declaration of `member`, rather than a comment
/// or prose that merely mentions it. The words before the member must all be
/// declaration modifiers or keywords.
fn declares_member(line: &str, member: &str) -> bool {
    let line = line.trim();
    if line.is_empty() || line.starts_with(['*', '/', '@']) {
        return false;
    }
    let lower = line.to_ascii_lowercase();
    let member = member.to_ascii_lowercase();
    let mut search = 0usize;
    let mut found = None;
    while let Some(index) = lower[search..].find(&member) {
        let index = search + index;
        let after = index + member.len();
        let whole = lower[after..]
            .chars()
            .next()
            .is_none_or(|character| !character.is_alphanumeric() && character != '_');
        if whole {
            found = Some(index);
            break;
        }
        search = after;
    }
    let Some(index) = found else {
        return false;
    };
    let prefix = &line[..index];
    prefix
        .split(|c: char| !c.is_ascii_alphabetic())
        .all(|word| {
            word.is_empty()
                || matches!(
                    word,
                    "declare"
                        | "export"
                        | "default"
                        | "abstract"
                        | "static"
                        | "readonly"
                        | "function"
                        | "class"
                        | "interface"
                        | "type"
                        | "enum"
                        | "namespace"
                        | "const"
                        | "let"
                        | "var"
                        | "get"
                        | "set"
                        | "async"
                        | "public"
                        | "private"
                        | "protected"
                        | "override"
                )
        })
}

/// The identifier a declaration line introduces, after its modifiers.
///
/// The declared name is authoritative: `class Child extends Owner` does not
/// declare `Owner`, so matching a substring would let the child's span stand in
/// for the parent and hide a member that is not inside it.
fn declared_name(line: &str) -> Option<&str> {
    let mut rest = line.trim();
    loop {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let (word, after) = rest.split_at(end);
        if word.is_empty() {
            return None;
        }
        rest = after.trim_start();
        match word {
            "export" | "default" | "declare" | "abstract" => {}
            "class" | "interface" | "namespace" | "type" | "enum" => {
                let end = rest
                    .find(|character: char| {
                        !(character.is_alphanumeric() || character == '_' || character == '$')
                    })
                    .unwrap_or(rest.len());
                return (end > 0).then_some(&rest[..end]);
            }
            _ => return None,
        }
    }
}

/// The line span of the declaration that starts on `start`. Braces in
/// comments and string literals do not open a span, so a documentation block
/// cannot extend a class over the following declaration.
fn declaration_span(lines: &[&str], start: usize, pairs: &[Option<usize>]) -> (usize, usize) {
    // A type alias ending in `;` has no body; the next declaration's brace
    // must not extend its span over unrelated members.
    if lines[start]
        .find(';')
        .is_some_and(|semi| lines[start].find('{').is_none_or(|brace| semi < brace))
    {
        return (start, start);
    }
    let open = (start..lines.len()).find(|line| pairs[*line].is_some());
    open.map_or((start, start), |open| (start, pairs[open].unwrap_or(open)))
}

/// The brace lines of a source file, ignoring comments and quoted text.
/// A `{` is paired with the line of its matching `}`; declarations whose
/// brace is on the next line still get the correct span.
fn brace_pairs(lines: &[&str]) -> Vec<Option<usize>> {
    let mut pairs = vec![None; lines.len()];
    let mut opens = Vec::new();
    let mut line = 0usize;
    let mut index = 0usize;
    let mut block_comment = false;
    let mut quote = None;
    while line < lines.len() {
        let bytes = lines[line].as_bytes();
        while index < bytes.len() {
            if block_comment {
                if bytes[index..].starts_with(b"*/") {
                    block_comment = false;
                    index += 2;
                } else {
                    index += 1;
                }
                continue;
            }
            if let Some(character) = quote {
                if bytes[index] == b'\\' {
                    index += 2;
                    continue;
                }
                if bytes[index] == character {
                    quote = None;
                }
                index += 1;
                continue;
            }
            if bytes[index..].starts_with(b"//") {
                break;
            }
            if bytes[index..].starts_with(b"/*") {
                block_comment = true;
                index += 2;
                continue;
            }
            match bytes[index] {
                b'"' | b'\'' | b'`' => quote = Some(bytes[index]),
                b'{' => opens.push(line),
                b'}' => {
                    if let Some(open) = opens.pop() {
                        pairs[open] = Some(line);
                    }
                }
                _ => {}
            }
            index += 1;
        }
        index = 0;
        line += 1;
    }
    pairs
}

/// The declarations that enclose a member line, outermost first. The member
/// line itself is included when it is also a declaration, so a top-level type
/// and a nested class are both represented by their full path.
fn declaration_chain(text: &str, member_line: usize) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    let pairs = brace_pairs(&lines);
    let mut chain = Vec::new();
    for (start, line) in lines.iter().enumerate().take(member_line + 1) {
        let Some(name) = declared_name(line) else {
            continue;
        };
        let (_, end) = declaration_span(&lines, start, &pairs);
        if start <= member_line && member_line <= end {
            chain.push((start, name.to_owned()));
        }
    }
    chain.sort_by_key(|(start, _)| *start);
    chain.into_iter().map(|(_, name)| name).collect()
}

/// The module's exported namespace alias (`text` for `@ohos.graphics.text`).
/// An owner path may repeat that alias without a matching `namespace`
/// declaration in the file.
fn module_alias(module: &str) -> Option<&str> {
    let module = module.trim().trim_matches('"');
    let alias = module.rsplit(['/', '.']).next()?;
    (!alias.is_empty()).then_some(alias)
}

/// The owner segments that the declaration chain must match. A module alias
/// at the front of the owner is namespace syntax, not a class declaration.
fn owner_segments(owner: &str, module: Option<&str>) -> Vec<String> {
    let mut segments: Vec<String> = owner
        .split('.')
        .map(|segment| segment.trim().trim_matches('"').to_owned())
        .filter(|segment| !segment.is_empty())
        .collect();
    if let Some(alias) = module.and_then(module_alias)
        && segments
            .first()
            .is_some_and(|segment| normalized_word(segment) == normalized_word(alias))
    {
        segments.remove(0);
    }
    segments
}

fn declares_owner(
    text: &str,
    owner: Option<&str>,
    module: Option<&str>,
    member_line: usize,
) -> bool {
    let Some(owner) = owner else {
        return module.is_some();
    };
    let expected = owner_segments(owner, module);
    if expected.is_empty() {
        return module.is_some();
    }
    let lines: Vec<&str> = text.lines().collect();
    let member_declaration = lines.get(member_line).and_then(|line| declared_name(line));
    let mut chain = declaration_chain(text, member_line);
    if let Some(alias) = module.and_then(module_alias)
        && chain
            .first()
            .is_some_and(|segment| normalized_word(segment) == normalized_word(alias))
    {
        chain.remove(0);
    }
    if chain == expected {
        return true;
    }
    // A class/interface declaration is both the owner's member and its own
    // declaration. `util.TextEncoder` therefore names the chain
    // `[util, TextEncoder]`, not an ambiguous same-named member of `util`.
    chain.len() == expected.len() + 1
        && chain[..expected.len()] == expected
        && member_declaration.is_some_and(|member| chain.last().is_some_and(|last| last == member))
}

fn symbol_matches_declaration_line(symbol: &SymbolTarget, file: &str) -> bool {
    let Some(declaration) = declaration_at(file) else {
        return false;
    };
    let original = symbol;
    let symbol = symbol.declaration_name();
    let Some(symbol) = symbol else {
        return false;
    };
    let member = normalized_word(&symbol.member);
    if member.is_empty() || !declares_member(&declaration.line, &symbol.member) {
        return false;
    }
    let Some(prefix) = symbol.prefix else {
        // A bare name has no owner or module to compare. The file stem proves a
        // page target; a member name is evidence only when it is unique in the
        // file and sits in a declaration scope. A top-level declaration in a
        // differently named file stays unproven, not normalized by name alone.
        if symbol_matches_file(original, file) {
            return true;
        }
        if declared_name(&declaration.line) == Some(original.head.as_str()) {
            return false;
        }
        let text = std::fs::read_to_string(&declaration.path).unwrap_or_default();
        let occurrences = text
            .lines()
            .filter(|line| declares_member(line, &original.head))
            .count();
        return occurrences == 1 && !declaration_chain(&text, declaration.start).is_empty();
    };
    let module = original.module.as_deref();
    let text = std::fs::read_to_string(&declaration.path).unwrap_or_default();
    if !declares_owner(&text, symbol.owner.as_deref(), module, declaration.start) {
        return false;
    }
    // An owner-qualified spelling is proven by the declaration that encloses
    // the member line. Ambient classes need not be named after their file
    // (`BaseCustomComponent` lives in `common.d.ts`), so the file-name check
    // applies only to a module spelling, which has no owner to prove.
    if symbol.owner.is_some() {
        return true;
    }
    let prefix = normalized_word(prefix.rsplit('/').next().unwrap_or(&prefix));
    let file_stem = file_stem(file);
    let file_word = normalized_word(&file_stem);
    !prefix.is_empty()
        && !file_word.is_empty()
        && (prefix.contains(&file_word) || file_word.contains(&prefix))
}

/// The physical declarations behind a resolved spelling pair. The
/// adjudication keeps this beside the classification so a reader can check
/// the realpath, the declaration's line span, and the owner the official
/// spelling names instead of trusting a substring test.
pub fn hover_link_spelling_evidence(left: &[HoverLink], right: &[HoverLink]) -> Vec<Value> {
    let mut evidence = Vec::new();
    let mut used = vec![false; right.len()];
    for link in left {
        let Some(index) = right.iter().enumerate().position(|(index, candidate)| {
            !used[index]
                && link_labels_equal(link, candidate)
                && (hover_targets_equal(&link.target, &candidate.target)
                    || resolved_targets_equal(&link.target, &candidate.target))
        }) else {
            continue;
        };
        used[index] = true;
        let candidate = &right[index];
        if hover_targets_equal(&link.target, &candidate.target) {
            continue;
        }
        let (file, symbol) = match (hover_target(&link.target), hover_target(&candidate.target)) {
            (TargetShape::File(file), TargetShape::Symbol(symbol))
            | (TargetShape::Symbol(symbol), TargetShape::File(file)) => (file, symbol),
            _ => continue,
        };
        let Some(declaration) = declaration_at(&file) else {
            continue;
        };
        let Some(symbol) = symbol.declaration_name() else {
            continue;
        };
        let owner = symbol.owner.or(symbol.prefix).unwrap_or_default();
        evidence.push(serde_json::json!({
            "native": link.target,
            "official": candidate.target,
            "realpath": declaration.path.display().to_string(),
            "declarationStartLine": declaration.start + 1,
            "declarationEndLine": declaration.end + 1,
            "declaration": declaration.line,
            "owner": owner,
            "member": symbol.member,
        }));
    }
    evidence
}

/// A file's module stem: `span.d.ts` -> `span`, `@ohos.util.d.ts` ->
/// `@ohos.util`. The first-dot rule would call every `@ohos.*` file `@ohos`,
/// which cannot identify the module an official target names.
fn file_stem(file: &str) -> String {
    let path = file
        .strip_prefix("file://")
        .or_else(|| file.strip_prefix("file:"))
        .unwrap_or(file)
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .replace('\\', "/");
    let name = path.rsplit('/').next().unwrap_or_default();
    name.strip_suffix(".d.ts")
        .or_else(|| name.strip_suffix(".d.ets"))
        .or_else(|| name.strip_suffix(".ets"))
        .or_else(|| name.strip_suffix(".ts"))
        .unwrap_or(name)
        .to_owned()
}

/// A module spelling names the module's own declaration file, so the file
/// stem (percent-decoded) must be exactly that module specifier.
fn module_targets_file(module: &str, file: &str) -> bool {
    let module = module.trim().trim_matches('"');
    !module.is_empty() && percent_decode(&file_stem(file)) == module
}

/// A path spelling names a declaration file beside the documenting module
/// (`bundleManager/BundleInfo`). Only a whole path segment plus a declaration
/// extension matches; the directory prefix is not part of the target.
fn path_targets_file(path: &str, file: &str) -> bool {
    let target = path
        .trim()
        .trim_matches('"')
        .trim_start_matches("./")
        .trim_end_matches('/');
    if target.is_empty() || target.starts_with('@') || target.contains(['#', ':', '?', '\\']) {
        return false;
    }
    let file = file
        .strip_prefix("file://")
        .or_else(|| file.strip_prefix("file:"))
        .unwrap_or(file)
        .split(['?', '#'])
        .next()
        .unwrap_or_default();
    if target.contains("..") {
        return false;
    }
    let file = percent_decode(file).replace('\\', "/");
    for extension in [".d.ts", ".d.ets", ".ets", ".ts"] {
        let relative = if target.ends_with(extension) {
            target.to_owned()
        } else {
            format!("{target}{extension}")
        };
        for root in ["api", "component", "ets"] {
            if file.ends_with(&format!("/{root}/{relative}")) {
                return true;
            }
        }
    }
    false
}

fn hover_targets_equal(left: &str, right: &str) -> bool {
    let left = left.trim();
    let right = right.trim();
    if left == right {
        return true;
    }
    match (hover_target(left), hover_target(right)) {
        (TargetShape::Url(left), TargetShape::Url(right)) => left == right,
        (TargetShape::File(file), TargetShape::Module(module))
        | (TargetShape::Module(module), TargetShape::File(file)) => {
            module_targets_file(&module, &file)
        }
        (TargetShape::File(file), TargetShape::Path(path))
        | (TargetShape::Path(path), TargetShape::File(file)) => path_targets_file(&path, &file),
        (TargetShape::File(file), TargetShape::Symbol(symbol))
        | (TargetShape::Symbol(symbol), TargetShape::File(file)) => {
            symbol_matches_file(&symbol, &file)
        }
        _ => false,
    }
}

enum TargetShape {
    Url(String),
    File(String),
    /// A whole module (`@ohos.arkui.ArcList`), with no member part.
    Module(String),
    /// A declaration path beside the documenting module
    /// (`bundleManager/BundleInfo`), not a symbol.
    Path(String),
    Symbol(SymbolTarget),
}

struct SymbolTarget {
    module: Option<String>,
    /// The symbol as written, including a `#`/`~` member and a signature.
    symbol: String,
    /// The owner/head part the old file-stem rule compares.
    head: String,
}

/// The declaration an official target's spelling names: the member and the
/// owner/module prefix that must name the file it is declared in.
struct SymbolDeclaration {
    prefix: Option<String>,
    owner: Option<String>,
    member: String,
}

impl SymbolTarget {
    fn declaration_name(&self) -> Option<SymbolDeclaration> {
        let target = self.symbol.as_str();
        // Strip presentational suffixes the documentation writes after a name:
        // `<sup>8+</sup>` and a call signature.
        let target = target.split('<').next().unwrap_or(target);
        let target = target.trim();
        let (prefix, owner, member) = if let Some(module) = &self.module {
            let (owner, member) = split_owner_member(target);
            (Some(module.clone()), owner, member)
        } else if let Some((owner, member)) = target.split_once('#') {
            (Some(owner.to_owned()), Some(owner.to_owned()), member)
        } else if let Some((owner, member)) = target.rsplit_once('.') {
            (Some(owner.to_owned()), Some(owner.to_owned()), member)
        } else {
            (None, None, target)
        };
        let member = member
            .split(['(', ' ', '\t'])
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned();
        if member.is_empty() {
            return None;
        }
        let prefix = prefix.filter(|prefix| !prefix.is_empty() && prefix != "./");
        let owner = owner
            .map(|owner| owner.trim().to_owned())
            .filter(|owner| !owner.is_empty());
        Some(SymbolDeclaration {
            prefix,
            owner,
            member,
        })
    }
}

/// Split a symbol into the owner path before its last member separator. A
/// module target such as `fileUri.FileUri.constructor` names both the
/// namespace and the class, not just `constructor`.
fn split_owner_member(target: &str) -> (Option<String>, &str) {
    for separator in ['#', '~'] {
        if let Some((owner, member)) = target.rsplit_once(separator) {
            return (Some(owner.trim().to_owned()), member);
        }
    }
    if let Some((owner, member)) = target.rsplit_once('.') {
        return (Some(owner.trim().to_owned()), member);
    }
    (None, target)
}

fn hover_target(target: &str) -> TargetShape {
    let target: String = target.chars().filter(|c| !c.is_whitespace()).collect();
    let target = target.trim();
    if target
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("docroot:"))
        || target
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || target
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
    {
        return TargetShape::Url(target.to_owned());
    }
    if target
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"))
    {
        return TargetShape::File(target.to_owned());
    }
    let (module, symbol) = target
        .split_once(':')
        .map_or((None, target), |(module, symbol)| {
            (Some(module.trim_matches('"')), symbol)
        });
    if module.is_none() && target.starts_with('@') {
        return TargetShape::Module(target.to_owned());
    }
    if module.is_none()
        && target.contains('/')
        && !target.starts_with("./")
        && !target.starts_with("../")
    {
        return TargetShape::Path(target.to_owned());
    }
    let head = symbol.split(['#', '~']).next().unwrap_or(symbol);
    TargetShape::Symbol(SymbolTarget {
        module: module.map(str::to_owned),
        symbol: symbol.to_owned(),
        head: head.to_owned(),
    })
}

fn symbol_matches_file(symbol: &SymbolTarget, file: &str) -> bool {
    // A file-stem comparison identifies a module/page spelling. A `module:symbol`
    // or `owner.member` spelling names a declaration inside the file, so only
    // the declaration reader below can prove it; the stem alone would accept a
    // different member of the same module.
    if symbol.module.is_some()
        || symbol.symbol.contains(['#', '~'])
        || (symbol.head.contains('.')
            && !symbol.head.starts_with("./")
            && !symbol.head.starts_with("../"))
    {
        return false;
    }
    let file_stem = file_stem(file);
    let file_word = normalized_word(&file_stem);
    if file_word.is_empty() {
        return false;
    }
    if let Some(module) = symbol.module.as_deref() {
        let module_word = normalized_word(module.rsplit('/').next().unwrap_or(module));
        if !module_word.is_empty() && file_word == module_word {
            return true;
        }
    }
    let symbol_word = normalized_word(&symbol.head);
    if symbol_word == file_word {
        return true;
    }
    // `common` names the page `@ohos.app.ability.common.d.ts`; the module's
    // dotted suffix is its file identity, not a substring match.
    file_stem
        .rsplit('.')
        .next()
        .is_some_and(|last| !last.is_empty() && normalized_word(last) == symbol_word)
}

fn normalized_word(value: &str) -> String {
    value
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .flat_map(char::to_lowercase)
        .collect()
}

/// Whether two hover code projections name the same declaration shape.
///
/// The reference renders a module as `module "<path>"`; native hover renders
/// the source file as `module <path>.ets` (or `.ts` / `.d.ts`). The quotes and
/// source extension are representation, not a different module identity.
pub fn hover_code_equal(left: &str, right: &str) -> bool {
    fn normalize(value: &str) -> String {
        let mut value = collapse_whitespace(value);
        if let Some(path) = value.strip_prefix("module ") {
            let path = path.trim().trim_matches('"');
            let path = path
                .strip_suffix(".d.ts")
                .or_else(|| path.strip_suffix(".ets"))
                .or_else(|| path.strip_suffix(".ts"))
                .or_else(|| path.strip_suffix(".d.ets"))
                .unwrap_or(path);
            value = format!("module {path}");
        }
        if value.starts_with("(enum member) ")
            && let Some((declaration, initializer)) = value.split_once(" = ")
            && let Some(quote) = initializer.chars().next()
            && matches!(quote, '\'' | '"')
            && initializer.ends_with(quote)
        {
            value = format!(
                "{declaration} = \"{}\"",
                &initializer[quote.len_utf8()..initializer.len() - quote.len_utf8()]
            );
        }
        value
    }
    normalize(left) == normalize(right)
}

/// Whether two non-identical hover code projections differ only in a
/// declaration representation the protocol sides are allowed to spell
/// differently. The returned value names the rule for the adjudication ledger.
///
/// The projection is directional: `left` is native and `right` is the official
/// reference. It never removes a contract (`extends`/`implements`) from the
/// reference, and it never equates two different native contracts. It only
/// removes an official alias/enum-marker wrapper or native source detail that
/// the reference omitted.
pub fn hover_code_representation(left: &str, right: &str) -> Option<&'static str> {
    let left = dedup_hover_code_lines(left);
    let right = dedup_hover_code_lines(right);
    if left == right {
        return Some("hover-code-duplicate-signature");
    }
    if duplicate_callable_signature(&left, &right) {
        return Some("hover-code-duplicate-signature");
    }
    let left_flat = collapse_whitespace(&left);
    let right_flat = collapse_whitespace(&right);

    if normalize_import_specifier(&left_flat) == normalize_import_specifier(&right_flat) {
        return Some("hover-code-import-specifier");
    }

    let reference = strip_official_reference_wrapper(&right_flat);
    if left_flat == reference {
        return Some("hover-code-reference-wrapper");
    }

    let native_without_redundant_contract = strip_native_redundant_contract(&left_flat);
    if native_without_redundant_contract == reference {
        return Some("hover-code-native-declaration-detail");
    }

    callable_aggregate_equal(&left, &right).then_some("hover-code-callable-aggregate")
}

/// Native can publish a callable value as `function f(...)` followed by the
/// same callable signature without the `function` keyword. The reference
/// publishes the declaration once.
fn duplicate_callable_signature(left: &str, right: &str) -> bool {
    let left_lines = left.lines().map(collapse_whitespace).collect::<Vec<_>>();
    let right_lines = right.lines().map(collapse_whitespace).collect::<Vec<_>>();
    if left_lines.len() < 2 || right_lines.len() != 1 {
        return false;
    }
    let Some(callable) = left_lines[0].strip_prefix("function ") else {
        return false;
    };
    left_lines[1..].iter().all(|line| line == callable) && right_lines[0] == left_lines[0]
}

/// Remove consecutive and repeated declaration lines. A native callable value
/// can publish the same signature twice when the value and its annotated type
/// both carry it; the reference publishes it once.
fn dedup_hover_code_lines(value: &str) -> String {
    let mut seen = std::collections::HashSet::new();
    value
        .lines()
        .map(collapse_whitespace)
        .filter(|line| !line.is_empty())
        .filter(|line| seen.insert(line.clone()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `import Name from "module"` names the same binding as the reference's
/// `import Name`; the reference intentionally omits the specifier.
fn normalize_import_specifier(value: &str) -> String {
    let Some(rest) = value.strip_prefix("import ") else {
        return value.to_owned();
    };
    rest.split_once(" from \"").map_or_else(
        || value.to_owned(),
        |(binding, _)| format!("import {}", binding.trim()),
    )
}

/// The reference marks an alias or enum member with a stable prefix and may
/// append `import Alias`. Both describe the same declaration identity the
/// native payload names directly.
fn strip_official_reference_wrapper(value: &str) -> String {
    let value = value
        .strip_prefix("(alias) ")
        .or_else(|| value.strip_prefix("(enum member) "))
        .unwrap_or(value);
    value
        .rsplit_once(" import ")
        .map_or(value, |(declaration, _)| declaration)
        .trim()
        .to_owned()
}

/// Native may include decorators and a heritage clause the reference leaves
/// out. Remove those only from native when the reference has none; a different
/// native base therefore stays substantive.
fn strip_native_redundant_contract(value: &str) -> String {
    let mut value = value.trim().to_owned();
    while value.starts_with('@') {
        let Some(space) = value.find(' ') else {
            break;
        };
        value = value[space + 1..].trim_start().to_owned();
    }
    let Some((head, _)) = [" extends ", " implements "]
        .into_iter()
        .filter_map(|marker| value.find(marker).map(|index| (&value[..index], marker)))
        .min_by_key(|(head, _)| head.len())
    else {
        return normalize_implicit_void(&value);
    };
    normalize_implicit_void(head)
}

/// TypeScript omits `: void` for a function with no return annotation.
fn normalize_implicit_void(value: &str) -> String {
    if value.starts_with("function ") && value.ends_with(')') {
        return format!("{value}: void");
    }
    value.to_owned()
}

/// A callable value is one declaration plus its overload count. Native lists
/// each signature, while the reference shows one signature and `(+N overloads)`.
fn callable_aggregate_equal(left: &str, right: &str) -> bool {
    let Some(left) = callable_aggregate_parts(left) else {
        return false;
    };
    let Some(right) = callable_aggregate_parts(right) else {
        return false;
    };
    left.0 == right.0
        && left.1 == right.1
        && normalize_callable_signature(left.2) == normalize_callable_signature(right.2)
}

fn callable_aggregate_parts(value: &str) -> Option<(String, usize, &str)> {
    let mut lines = value.lines().map(str::trim).filter(|line| !line.is_empty());
    let base = lines.next()?.to_owned();
    let remaining: Vec<&str> = lines.collect();
    if remaining.is_empty() {
        return None;
    }
    let mut count = 0usize;
    let mut displayed = None;
    for line in remaining {
        if line == base {
            continue;
        }
        if !line.starts_with('(') {
            return None;
        }
        count += 1;
        displayed.get_or_insert(line);
        if let Some(extra) = overload_count(line) {
            count = extra.max(count);
        }
    }
    Some((base, count, displayed?))
}

fn overload_count(line: &str) -> Option<usize> {
    let start = line.find("(+")? + 2;
    let digits = line
        .get(start..)?
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>();
    let extra: usize = digits.parse().ok()?;
    line.get(start + digits.len()..)?
        .trim_start()
        .starts_with("overload")
        .then_some(extra.saturating_add(1))
}

fn normalize_callable_signature(value: &str) -> String {
    let value = value
        .split(" (+")
        .next()
        .unwrap_or(value)
        .trim()
        .replace(" => ", ": ");
    normalize_implicit_void(&value)
}

/// A text edit with a protocol range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
    pub range: Range,
    pub new_text: String,
}

/// One completion item projected onto label and insertion text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionItemView {
    /// The label with trailing/leading whitespace removed.
    pub label: String,
    pub insert_text: Option<String>,
    pub text_edit: Option<TextEdit>,
}

impl CompletionItemView {
    /// The text this item would insert when no `textEdit` is supplied.
    pub fn insertion_text(&self) -> &str {
        self.insert_text.as_deref().unwrap_or(&self.label)
    }
}

/// One completion answer projected onto its ordered items.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionView {
    pub empty: bool,
    pub is_incomplete: bool,
    pub items: Vec<CompletionItemView>,
}

/// Project a completion answer (list wrapper or bare array) onto its items.
pub fn completion_view(value: &Value) -> CompletionView {
    let (items, is_incomplete) = match value {
        Value::Null => (Vec::new(), false),
        Value::Array(items) => (items.clone(), false),
        Value::Object(object) => (
            object
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            object
                .get("isIncomplete")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ),
        _ => (Vec::new(), false),
    };
    let items: Vec<CompletionItemView> = items
        .iter()
        .filter_map(|item| {
            let object = item.as_object()?;
            let label = object
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned();
            let text_edit = object
                .get("textEdit")
                .filter(|edit| edit.is_object())
                .and_then(|edit| {
                    Some(TextEdit {
                        range: parse_range(edit.get("range")?)?,
                        new_text: edit.get("newText")?.as_str()?.to_owned(),
                    })
                });
            let insert_text = object
                .get("insertText")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Some(CompletionItemView {
                label,
                insert_text,
                text_edit,
            })
        })
        .collect();
    CompletionView {
        empty: items.is_empty(),
        is_incomplete,
        items,
    }
}

/// Why applying a text edit failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditError {
    /// A range points past the end of a line or inside a multi-unit character.
    InvalidPosition,
    /// Two edits overlap or cross, so there is no single valid result.
    Overlapping,
}

/// The byte offset of one protocol position in `text`.
fn offset_at(text: &str, position: Position, encoding: &str) -> Result<usize, EditError> {
    let mut line = 0u32;
    let mut line_start = 0usize;
    let mut line_end = text.len();
    for (index, byte) in text.as_bytes().iter().copied().enumerate() {
        if line == position.line {
            let mut units = 0u32;
            for (offset, character) in text[line_start..].char_indices() {
                if character == '\n' || character == '\r' {
                    line_end = line_start + offset;
                    break;
                }
                if units == position.character {
                    return Ok(line_start + offset);
                }
                let width = match encoding {
                    "utf-8" => u32::try_from(character.len_utf8()).unwrap_or(u32::MAX),
                    "utf-32" => 1,
                    _ => u32::try_from(character.len_utf16()).unwrap_or(u32::MAX),
                };
                if units.saturating_add(width) > position.character {
                    return Err(EditError::InvalidPosition);
                }
                units += width;
                line_end = line_start + offset + character.len_utf8();
            }
            if units < position.character {
                return Err(EditError::InvalidPosition);
            }
            return Ok(line_end);
        }
        if byte == b'\n' {
            line += 1;
            line_start = index + 1;
            if line > position.line {
                break;
            }
        }
    }
    Err(EditError::InvalidPosition)
}

/// Apply non-overlapping text edits to `text`.
///
/// `encoding` is the `character` unit the ranges are expressed in (`utf-8`,
/// `utf-16` or `utf-32`); any other value uses the LSP default `utf-16`.
/// Edits must not overlap; a request that does not describe a single result is
/// rejected instead of guessed.
pub fn apply_text_edits(
    text: &str,
    edits: &[TextEdit],
    encoding: &str,
) -> Result<String, EditError> {
    let mut resolved = Vec::with_capacity(edits.len());
    for edit in edits {
        let start = offset_at(text, edit.range.start, encoding)?;
        let end = offset_at(text, edit.range.end, encoding)?;
        if start > end {
            return Err(EditError::InvalidPosition);
        }
        resolved.push((start, end, edit.new_text.as_str()));
    }
    resolved.sort_by_key(|edit| edit.0);
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0;
    for (start, end, new_text) in resolved {
        if start < cursor {
            return Err(EditError::Overlapping);
        }
        output.push_str(&text[cursor..start]);
        output.push_str(new_text);
        cursor = end;
    }
    output.push_str(&text[cursor..]);
    Ok(output)
}

/// The resulting document text after applying one completion item at `request`.
pub fn applied_completion_text(
    document: &str,
    request: Position,
    item: &CompletionItemView,
    encoding: &str,
) -> Result<String, EditError> {
    match &item.text_edit {
        Some(edit) => apply_text_edits(document, std::slice::from_ref(edit), encoding),
        None => apply_text_edits(
            document,
            &[TextEdit {
                range: Range {
                    start: request,
                    end: request,
                },
                new_text: item.insertion_text().to_owned(),
            }],
            encoding,
        ),
    }
}

/// One diagnostic item projected onto its comparable fields.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct DiagnosticItemView {
    /// `code` flattened to its textual form (numbers keep their digits).
    pub code: String,
    pub source: String,
    pub severity: Option<i64>,
    pub range: Option<Range>,
    /// The message with runs of whitespace folded.
    pub message: String,
}

fn code_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(boolean)) => boolean.to_string(),
        Some(other) => other.to_string(),
    }
}

/// Project a diagnostic full report onto its item fields.
///
/// The report's server-local `resultId` is not part of an item: a token-only
/// difference is not a diagnostic difference (that normalization already exists
/// in [`normalize`]; keeping it here makes the semantic view self-contained).
pub fn diagnostic_items(value: &Value) -> Vec<DiagnosticItemView> {
    let empty = Vec::new();
    let items = match value {
        Value::Object(object) => object
            .get("items")
            .and_then(Value::as_array)
            .unwrap_or(&empty),
        Value::Array(items) => items,
        _ => &empty,
    };
    items
        .iter()
        .filter_map(|item| {
            let object = item.as_object()?;
            Some(DiagnosticItemView {
                code: code_text(object.get("code")),
                source: object
                    .get("source")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                severity: object.get("severity").and_then(Value::as_i64),
                range: object.get("range").and_then(parse_range),
                message: collapse_whitespace(
                    object
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                ),
            })
        })
        .collect()
}

/// One document/workspace symbol flattened to `(name, file, start)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolEntry {
    pub name: String,
    pub file: CanonicalFile,
    /// Start of the symbol name (`selectionRange`), used by the key.
    pub start: Option<Position>,
    pub selection_range: Option<Range>,
    pub range: Option<Range>,
    pub kind: Option<i64>,
    pub container: Option<String>,
    /// `true` when the answer was a flat `SymbolInformation`, `false` for a
    /// `DocumentSymbol` tree entry.
    pub flat: bool,
}

fn read_symbol(
    item: &Value,
    default: Option<&CanonicalFile>,
    project_root: Option<&str>,
) -> Option<(SymbolEntry, Option<CanonicalFile>)> {
    let object = item.as_object()?;
    let name = object.get("name").and_then(Value::as_str)?.to_owned();
    let location = object.get("location");
    let (flat, file, range) = match location {
        Some(Value::Object(location)) => {
            let uri = location.get("uri").and_then(Value::as_str)?;
            (
                true,
                canonical_file(uri, project_root),
                location.get("range").and_then(parse_range),
            )
        }
        Some(Value::String(uri)) => (true, canonical_file(uri, project_root), None),
        _ => (
            false,
            default.cloned(),
            object.get("range").and_then(parse_range),
        ),
    };
    let file = file?;
    let selection_range = object.get("selectionRange").and_then(parse_range).or(range);
    let start = selection_range
        .map(|range| range.start)
        .or(range.map(|range| range.start));
    let entry = SymbolEntry {
        name,
        file: file.clone(),
        start,
        selection_range,
        range,
        kind: object.get("kind").and_then(Value::as_i64),
        container: object
            .get("containerName")
            .and_then(Value::as_str)
            .map(str::to_owned),
        flat,
    };
    Some((entry, Some(file)))
}

fn walk_symbols(
    items: &[Value],
    default: Option<&CanonicalFile>,
    project_root: Option<&str>,
    entries: &mut Vec<SymbolEntry>,
) {
    for item in items {
        if let Some((entry, file)) = read_symbol(item, default, project_root) {
            if let Some(children) = item.get("children").and_then(Value::as_array) {
                walk_symbols(children, file.as_ref(), project_root, entries);
            }
            entries.push(entry);
        }
    }
}

/// Flatten a document-symbol tree or a flat `SymbolInformation` list.
///
/// A tree entry carries its file implicitly (`default_file`); a flat entry
/// carries an absolute `location.uri`. Children are walked before their parent
/// is pushed, so the returned order is the stable post-order of the tree.
pub fn symbol_entries(
    value: &Value,
    default_file: Option<&str>,
    project_root: Option<&str>,
) -> Vec<SymbolEntry> {
    let default = default_file.and_then(|file| canonical_file(file, project_root));
    let mut entries = Vec::new();
    match value {
        Value::Array(items) => walk_symbols(items, default.as_ref(), project_root, &mut entries),
        Value::Object(object) => {
            if let Some(items) = object.get("items").and_then(Value::as_array) {
                walk_symbols(items, default.as_ref(), project_root, &mut entries);
            } else {
                walk_symbols(
                    std::slice::from_ref(value),
                    default.as_ref(),
                    project_root,
                    &mut entries,
                );
            }
        }
        _ => {}
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn location(uri: &str, line: u64, character: u64) -> Value {
        json!({
            "uri": uri,
            "range": {
                "start": { "line": line, "character": character },
                "end": { "line": line, "character": character + 1 },
            },
        })
    }

    #[test]
    fn only_full_diagnostic_cache_tokens_are_ignored() {
        let method = "textDocument/diagnostic";
        let a = json!({"kind": "full", "resultId": "native", "items": []});
        let b = json!({"kind": "full", "resultId": "official", "items": []});
        let comparison = crate::diff::compare(method, &a, &b);
        assert!(!comparison.raw_equal);
        assert!(comparison.normalized_equal);
        let changed =
            json!({"kind": "full", "resultId": "official", "items": [{"message": "unused"}]});
        assert!(!crate::diff::compare(method, &a, &changed).normalized_equal);
        for answer in [
            json!({"kind": "unchanged", "resultId": "native"}),
            json!({"kind": "full", "resultId": 42, "items": []}),
            json!({"kind": "full", "resultId": "native"}),
        ] {
            assert_eq!(normalize(method, &answer), answer);
        }
    }

    #[test]
    fn reference_order_is_normalized_but_duplicates_survive() {
        let answer = json!([
            location("file:///b.ets", 2, 0),
            location("file:///a.ets", 1, 0),
            location("file:///a.ets", 1, 0),
        ]);
        let normalized = normalize("textDocument/references", &answer);
        let items = normalized.as_array().unwrap();
        assert_eq!(items.len(), 3, "a duplicate is a candidate, not noise");
        assert_eq!(items[0]["uri"], json!("file:///a.ets"));
        assert_eq!(items[1]["uri"], json!("file:///a.ets"));
        assert_eq!(items[2]["uri"], json!("file:///b.ets"));
    }

    #[test]
    fn canonical_files_drop_fragments_and_resolve_symlinks() {
        assert_eq!(
            canonical_file("file:///workspace/a.ets#L3", None)
                .unwrap()
                .path,
            "/workspace/a.ets"
        );

        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let real = dir.path().join("real.ets");
            std::fs::write(&real, "").unwrap();
            let link = dir.path().join("link.ets");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let linked = canonical_file(&format!("file://{}", link.display()), None).unwrap();
            let resolved = canonical_file(&format!("file://{}", real.display()), None).unwrap();
            assert_eq!(linked.path, resolved.path);
        }
    }

    #[test]
    fn target_uris_normalize_fragments_percent_escapes_and_symlinks() {
        assert_eq!(
            canonical_target_uri("file:///a%20b.ets#L3"),
            "file:///a b.ets"
        );
        assert_eq!(canonical_target_uri("file:///a%40b.ets"), "file:///a@b.ets");
        assert_eq!(
            canonical_target_uri("untitled:Untitled-1"),
            "untitled:Untitled-1"
        );

        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let real = dir.path().join("real.ets");
            std::fs::write(&real, "").unwrap();
            let link = dir.path().join("link.ets");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let linked = json!([location(&format!("file://{}", link.display()), 1, 2)]);
            let resolved = json!([location(&format!("file://{}", real.display()), 1, 2)]);
            assert!(
                crate::diff::compare("textDocument/references", &linked, &resolved)
                    .normalized_equal,
                "two package spellings of one file are one declaration"
            );
        }

        let left = json!([location("file:///a.ets", 0, 0)]);
        let right = json!([location("file:///b.ets", 0, 0)]);
        assert!(
            !crate::diff::compare("textDocument/references", &left, &right).normalized_equal,
            "different files stay different"
        );
    }

    #[test]
    fn one_file_keeps_two_declarations_distinct_after_uri_normalization() {
        // The fragment is not part of the file identity, but the range is: two
        // declarations in one file must not collapse into one target.
        let both = json!([
            location("file:///a.ets#L3", 3, 0),
            location("file:///a.ets#L9", 9, 0),
        ]);
        let one = json!([location("file:///a.ets", 3, 0)]);
        assert!(
            !crate::diff::compare("textDocument/references", &both, &one).normalized_equal,
            "same file, different ranges stay different"
        );
        assert_eq!(
            normalize("textDocument/references", &both)
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn definition_arrays_are_normalized_and_single_objects_are_untouched() {
        let array = json!([
            location("file:///b.ets", 0, 0),
            location("file:///a.ets", 0, 0),
        ]);
        let normalized = normalize("textDocument/definition", &array);
        assert_eq!(normalized[0]["uri"], json!("file:///a.ets"));

        let single = location("file:///b.ets", 0, 0);
        assert_eq!(normalize("textDocument/definition", &single), single);
    }

    #[test]
    fn workspace_symbols_sort_by_name_and_location() {
        let answer = json!([
            { "name": "b", "kind": 12, "location": location("file:///a.ets", 0, 0) },
            { "name": "a", "kind": 12, "location": location("file:///z.ets", 0, 0) },
        ]);
        let normalized = normalize("workspace/symbol", &answer);
        assert_eq!(normalized[0]["name"], json!("a"));
        assert_eq!(normalized[1]["name"], json!("b"));
    }

    #[test]
    fn completion_order_and_meaningful_fields_are_preserved() {
        let answer = json!({
            "isIncomplete": true,
            "items": [
                { "label": "b", "sortText": "2", "data": { "x": 1 } },
                { "label": "a", "sortText": "1" },
            ],
        });
        assert_eq!(normalize("textDocument/completion", &answer), answer);
    }

    #[test]
    fn empty_answers_are_recognized_by_method_semantics() {
        assert!(is_empty_answer("textDocument/hover", &json!(null)));
        assert!(is_empty_answer("textDocument/references", &json!([])));
        assert!(is_empty_answer(
            "textDocument/completion",
            &json!({ "isIncomplete": false, "items": [] })
        ));
        assert!(is_empty_answer(
            "textDocument/diagnostic",
            &json!({ "kind": "full", "items": [] })
        ));
        assert!(is_empty_answer(
            "textDocument/diagnostic",
            &json!({ "kind": "unchanged" })
        ));
        assert!(!is_empty_answer(
            "textDocument/hover",
            &json!({ "contents": { "kind": "plaintext", "value": "x" } })
        ));
        assert!(!is_empty_answer(
            "textDocument/completion",
            &json!({ "isIncomplete": false, "items": [{ "label": "x" }] })
        ));
        assert!(!is_empty_answer(
            "textDocument/references",
            &json!([{ "uri": "file:///a", "range": {} }])
        ));
    }

    #[test]
    fn null_and_an_empty_array_are_different_answers() {
        assert!(is_empty(&json!(null)));
        assert!(is_empty(&json!([])));
        assert!(!is_empty(&json!([{}])));
        assert_ne!(normalize("textDocument/hover", &json!(null)), json!([]));
    }

    #[test]
    fn uri_percent_decoding_matches_both_sides_of_the_same_file() {
        let root = Some("/workspace/project");
        let encoded = canonical_file(
            "file:///workspace/project/ets/kits/%40kit.AbilityKit.d.ts",
            root,
        )
        .unwrap();
        let plain = canonical_file(
            "file:///workspace/project/ets/kits/@kit.AbilityKit.d.ts",
            root,
        )
        .unwrap();
        assert_eq!(encoded, plain);
        assert_eq!(encoded.path, "ets/kits/@kit.AbilityKit.d.ts");
        let spaced = canonical_file("file:///workspace/project/a%20b/common.d.ts", root).unwrap();
        assert_eq!(spaced.path, "a b/common.d.ts");
    }

    #[test]
    fn toolchain_roots_are_installation_independent_keys_but_not_equal_paths() {
        let root = Some("/workspace/project");
        let hapx = canonical_file(
            "file:///toolchain/hapx/ide/sdk/default/openharmony/ets/component/common.d.ts",
            root,
        )
        .unwrap();
        let devenco = canonical_file(
            "file:///toolchain/deveco/plugins/openharmony/ace-server/node_modules/typescript/lib/lib.es5.d.ts",
            root,
        )
        .unwrap();
        assert_eq!(hapx.tier, FileTier::SdkEts);
        assert_eq!(
            toolchain_relative(&hapx),
            Some((FileTier::SdkEts, "component/common.d.ts".to_owned()))
        );
        assert_eq!(
            toolchain_relative(&devenco),
            Some((FileTier::TypeScriptLib, "lib.es5.d.ts".to_owned()))
        );
        let project = canonical_file("file:///workspace/project/a.ets", root).unwrap();
        assert_eq!(project.tier, FileTier::Project);
        assert_eq!(toolchain_relative(&project), None);
    }

    #[test]
    fn html_entities_in_vendor_hover_are_decoded() {
        let view = hover_view(&serde_json::json!({
            "contents": {
                "kind": "plaintext",
                "value": "{\"info\":[{\"code\":{\"language\":\"ts\",\"value\":\"const f: (x: number) =&gt; string &amp; T\"},\"data\":[{\"document\":\"a &lt; b\",\"tags\":[\"@since 7\"]}]}]}"
            }
        }));
        assert_eq!(view.code, "const f: (x: number) => string & T");
        assert_eq!(view.documentation, "a < b");
        assert_eq!(view.tags, vec!["@since 7".to_owned()]);
        assert!(view.vendor);
    }

    #[test]
    fn native_annotation_lines_are_counted_and_removed() {
        let view = hover_view(&serde_json::json!({
            "contents": {
                "kind": "markdown",
                "value": "```ets\nclass DemoConstants\n```\n\ndeclared at line 15, character 13 in DemoConstants.ets\ntype: DemoConstants"
            }
        }));
        assert_eq!(view.code, "class DemoConstants");
        assert_eq!(view.documentation, "");
        assert_eq!(view.location_notes, 1);
        assert_eq!(view.type_notes, 1);
        assert!(!view.vendor);
    }

    #[test]
    fn wrapped_tag_continuations_belong_to_the_tag_not_the_body() {
        let view = hover_view(&serde_json::json!({
            "contents": {
                "kind": "markdown",
                "value": "```ets\nclass Widget\n```\n\nBody prose.\n\n@param src - first line\nsecond line\n@since 7\n\ndeclared at line 3, character 6"
            }
        }));
        assert_eq!(view.documentation, "Body prose.");
        assert_eq!(
            view.tags,
            vec![
                "@param src - first line\nsecond line".to_owned(),
                "@since 7".to_owned()
            ]
        );
    }

    #[test]
    fn a_blank_line_ends_a_tag_and_starts_the_next_documents_body() {
        let view = hover_view(&serde_json::json!({
            "contents": {
                "kind": "markdown",
                "value": "```ets\nclass Widget\n```\n\nFirst document.\n\n@since 7\n\nSecond document.\n\n@param src - the source\n@since 8\n\ndeclared at line 3, character 6"
            }
        }));
        assert_eq!(view.documentation, "First document.\n\nSecond document.");
        assert_eq!(
            view.tags,
            vec![
                "@since 7".to_owned(),
                "@param src - the source".to_owned(),
                "@since 8".to_owned()
            ]
        );
    }

    #[test]
    fn a_file_link_and_a_symbol_spelling_resolve_to_the_declaration_line() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("common.d.ts");
        std::fs::write(
            &path,
            "declare class CommonMethod {\n  borderRadius(value: number): void;\n}\n",
        )
        .expect("write declaration");
        let file = format!("file://{}#L2", path.display());
        let native = [HoverLink {
            label: "borderRadius".to_owned(),
            target: file.clone(),
        }];
        let official = [HoverLink {
            label: "borderRadius".to_owned(),
            target: "CommonMethod#borderRadius".to_owned(),
        }];
        assert!(!hover_links_equal(&native, &official));
        assert!(hover_links_equal_resolved(&native, &official));
        let evidence = hover_link_spelling_evidence(&native, &official);
        assert_eq!(evidence.len(), 1);
        assert_eq!(evidence[0]["declarationStartLine"], 2);
        assert_eq!(evidence[0]["declarationEndLine"], 2);
        assert_eq!(evidence[0]["owner"], "CommonMethod");
        assert!(
            evidence[0]["realpath"]
                .as_str()
                .is_some_and(|path| path.ends_with("common.d.ts"))
        );
        let wrong_member = [HoverLink {
            label: "borderRadius".to_owned(),
            target: "CommonMethod#padding".to_owned(),
        }];
        assert!(!hover_links_equal_resolved(&native, &wrong_member));
        let module_path = dir.path().join("@ohos.curves.d.ts");
        std::fs::write(
            &module_path,
            "function springMotion(response?: number): ICurve;\n",
        )
        .expect("write module");
        let module_native = [HoverLink {
            label: "springMotion".to_owned(),
            target: format!("file://{}#L1", module_path.display()),
        }];
        let module_official = [HoverLink {
            label: "springMotion".to_owned(),
            target: "@ohos.curves:curves.springMotion".to_owned(),
        }];
        assert!(hover_links_equal_resolved(&module_native, &module_official));
        let missing_file = [HoverLink {
            label: "borderRadius".to_owned(),
            target: format!("file://{}#L2", dir.path().join("missing.d.ts").display()),
        }];
        assert!(!hover_links_equal_resolved(&missing_file, &official));
        let comment = dir.path().join("comment.d.ts");
        std::fs::write(
            &comment,
            "// borderRadius(value: number): void;\ndeclare class CommonMethod {\n  padding(): void;\n}\n",
        )
        .expect("write comment");
        let commented = [HoverLink {
            label: "borderRadius".to_owned(),
            target: format!("file://{}#L1", comment.display()),
        }];
        assert!(!hover_links_equal_resolved(&commented, &official));
        let other_dir = tempfile::tempdir().expect("other tempdir");
        let other = other_dir.path().join("common.d.ts");
        std::fs::write(
            &other,
            "declare class Other {\n  borderRadius(value: number): void;\n}\n",
        )
        .expect("write other owner");
        let same_stem = [HoverLink {
            label: "borderRadius".to_owned(),
            target: format!("file://{}#L2", other.display()),
        }];
        assert!(!hover_links_equal_resolved(&same_stem, &official));
        let module_path = dir.path().join("@ohos.graphics.text.d.ts");
        std::fs::write(
            &module_path,
            "declare class FontCollection {\n  loadFontSync(name: string): void;\n}\n\ndeclare class Other {\n  loadFontSync(name: string): void;\n}\n",
        )
        .expect("write module owners");
        let owner = [HoverLink {
            label: "loadFontSync".to_owned(),
            target: "@ohos.graphics.text:text.FontCollection#loadFontSync".to_owned(),
        }];
        let inside = [HoverLink {
            label: "loadFontSync".to_owned(),
            target: format!("file://{}#L2", module_path.display()),
        }];
        let outside = [HoverLink {
            label: "loadFontSync".to_owned(),
            target: format!("file://{}#L6", module_path.display()),
        }];
        assert!(hover_links_equal_resolved(&inside, &owner));
        assert!(!hover_links_equal_resolved(&outside, &owner));
        let evidence = hover_link_spelling_evidence(&inside, &owner);
        assert_eq!(evidence[0]["owner"], "text.FontCollection");
    }

    #[test]
    fn a_namespace_qualified_class_is_its_own_declaration() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("@ohos.util.d.ts");
        std::fs::write(
            &path,
            "declare namespace util {\n  class TextEncoder {\n  }\n}\n",
        )
        .expect("write util declarations");
        let native = [HoverLink {
            label: "TextEncoder".to_owned(),
            target: format!("file://{}#L2", path.display()),
        }];
        let official = [HoverLink {
            label: "TextEncoder".to_owned(),
            target: "util.TextEncoder".to_owned(),
        }];
        assert!(hover_links_equal_resolved(&native, &official));
    }

    #[test]
    fn a_module_owner_path_must_match_the_class_that_declares_the_member() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("@ohos.file.fileuri.d.ts");
        std::fs::write(
            &path,
            "declare type Unrelated = 'x';\ndeclare namespace fileUri {\n  class FileUri {\n    constructor(uri: string);\n  }\n}\n\nclass Other {\n  constructor();\n}\n",
        )
        .expect("write module declarations");
        let official = [HoverLink {
            label: "application sandbox URIs".to_owned(),
            target: "@ohos.file.fileuri:fileUri.FileUri.constructor".to_owned(),
        }];
        let file_uri = [HoverLink {
            label: "application sandbox URIs".to_owned(),
            target: format!("file://{}#L4", path.display()),
        }];
        assert!(hover_links_equal_resolved(&file_uri, &official));
        assert_eq!(
            hover_link_spelling_evidence(&file_uri, &official)[0]["owner"],
            "fileUri.FileUri"
        );
        let other = [HoverLink {
            label: "application sandbox URIs".to_owned(),
            target: format!("file://{}#L9", path.display()),
        }];
        assert!(!hover_links_equal_resolved(&other, &official));
    }

    #[test]
    fn a_path_target_must_match_the_document_root_not_only_its_suffix() {
        let dir = tempfile::tempdir().expect("tempdir");
        let api = dir.path().join("api").join("bundleManager");
        std::fs::create_dir_all(&api).expect("create api root");
        let bundle = api.join("BundleInfo.d.ts");
        std::fs::write(&bundle, "export interface BundleInfo {}\n").expect("write bundle info");
        let official = [HoverLink {
            label: "bundle information".to_owned(),
            target: "bundleManager/BundleInfo".to_owned(),
        }];
        let native = [HoverLink {
            label: "bundle information".to_owned(),
            target: format!("file://{}#L1", bundle.display()),
        }];
        assert!(hover_links_equal(&native, &official));
        let other = dir
            .path()
            .join("other")
            .join("bundleManager")
            .join("BundleInfo.d.ts");
        std::fs::create_dir_all(other.parent().expect("other parent")).expect("create other root");
        std::fs::write(&other, "export interface BundleInfo {}\n").expect("write other bundle");
        let same_suffix = [HoverLink {
            label: "bundle information".to_owned(),
            target: format!("file://{}#L1", other.display()),
        }];
        assert!(!hover_links_equal(&same_suffix, &official));
    }

    #[test]
    fn a_bare_symbol_is_not_proven_by_a_same_named_declaration_in_an_unrelated_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let navigation = dir.path().join("navigation.d.ts");
        std::fs::write(&navigation, "declare type NavBar = 'navBar';\n").expect("write navigation");
        let native = [HoverLink {
            label: "NavBar".to_owned(),
            target: format!("file://{}#L1", navigation.display()),
        }];
        let official = [HoverLink {
            label: "NavBar".to_owned(),
            target: "NavBar".to_owned(),
        }];
        assert!(!hover_links_equal_resolved(&native, &official));
        let unrelated = dir.path().join("unrelated.d.ts");
        std::fs::write(&unrelated, "declare type NavBar = 'x';\n").expect("write unrelated");
        let native = [HoverLink {
            label: "NavBar".to_owned(),
            target: format!("file://{}#L1", unrelated.display()),
        }];
        assert!(!hover_links_equal_resolved(&native, &official));

        let common = dir.path().join("common.d.ts");
        std::fs::write(
            &common,
            "declare class CommonMethod {\n  attributeModifier(): void;\n}\n",
        )
        .expect("write common");
        let member = [HoverLink {
            label: "attributeModifier".to_owned(),
            target: "attributeModifier".to_owned(),
        }];
        let native = [HoverLink {
            label: "attributeModifier".to_owned(),
            target: format!("file://{}#L2", common.display()),
        }];
        assert!(hover_links_equal_resolved(&native, &member));
    }

    #[test]
    fn module_page_target_matches_only_its_own_declaration_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let module = dir.path().join("@ohos.arkui.ArcList.d.ts");
        std::fs::write(&module, "declare namespace ArcList {}\n").expect("write module page");
        let native = [HoverLink {
            label: "ArcList".to_owned(),
            target: format!("file://{}#L1", module.display()),
        }];
        let official = [HoverLink {
            label: "ArcList".to_owned(),
            target: "@ohos.arkui.ArcList".to_owned(),
        }];
        assert!(hover_links_equal(&native, &official));
        assert!(hover_links_equal_resolved(&native, &official));
        let other_module = [HoverLink {
            label: "ArcList".to_owned(),
            target: "@ohos.arkui.ArcListItem".to_owned(),
        }];
        assert!(!hover_links_equal(&native, &other_module));
        assert!(!hover_links_equal_resolved(&native, &other_module));
    }

    #[test]
    fn a_relative_sibling_spelling_still_matches_its_page_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let span = dir.path().join("span.d.ts");
        std::fs::write(&span, "declare class Span {}\n").expect("write sibling page");
        let native = [HoverLink {
            label: "Span".to_owned(),
            target: format!("file://{}#L1", span.display()),
        }];
        let official = [HoverLink {
            label: "Span".to_owned(),
            target: "./span".to_owned(),
        }];
        assert!(hover_links_equal(&native, &official));
        assert!(hover_links_equal_resolved(&native, &official));
        let wrong = [HoverLink {
            label: "Span".to_owned(),
            target: "./image_span".to_owned(),
        }];
        assert!(!hover_links_equal(&native, &wrong));
    }

    #[test]
    fn declaration_path_target_matches_the_file_but_not_another_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let api = dir.path().join("api").join("bundleManager");
        std::fs::create_dir_all(&api).expect("create api dir");
        let bundle = api.join("BundleInfo.d.ts");
        std::fs::write(&bundle, "export interface BundleInfo {}\n").expect("write bundle info");
        let native = [HoverLink {
            label: "bundle information".to_owned(),
            target: format!("file://{}#L1", bundle.display()),
        }];
        let official = [HoverLink {
            label: "bundle information".to_owned(),
            target: "bundleManager/BundleInfo".to_owned(),
        }];
        assert!(hover_links_equal(&native, &official));
        assert!(hover_links_equal_resolved(&native, &official));
        for wrong in [
            "bundleManager/ApplicationInfo",
            "bundleManager/BundleInfo.d.ts/extra",
            "./bundleManager/BundleInfo",
        ] {
            let target = [HoverLink {
                label: "bundle information".to_owned(),
                target: wrong.to_owned(),
            }];
            assert!(
                !hover_links_equal(&native, &target),
                "{wrong} must not match"
            );
        }
        let other = dir.path().join("other").join("BundleInfo.d.ts");
        std::fs::create_dir_all(other.parent().expect("other parent")).expect("create other dir");
        std::fs::write(&other, "export interface BundleInfo {}\n").expect("write other bundle");
        let other_native = [HoverLink {
            label: "bundle information".to_owned(),
            target: format!("file://{}#L1", other.display()),
        }];
        assert!(!hover_links_equal(&other_native, &official));
    }

    #[test]
    fn path_module_prefix_resolves_the_declaration_it_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let api = dir.path().join("api").join("bundleManager");
        std::fs::create_dir_all(&api).expect("create api dir");
        let extension = api.join("ExtensionAbilityInfo.d.ts");
        std::fs::write(&extension, "export interface ExtensionAbilityInfo {}\n")
            .expect("write extension info");
        let native = [HoverLink {
            label: "ExtensionAbility information".to_owned(),
            target: format!("file://{}#L1", extension.display()),
        }];
        let official = [HoverLink {
            label: "ExtensionAbility information".to_owned(),
            target: "bundleManager/ExtensionAbilityInfo:ExtensionAbilityInfo".to_owned(),
        }];
        assert!(hover_links_equal_resolved(&native, &official));
        let wrong_member = [HoverLink {
            label: "ExtensionAbility information".to_owned(),
            target: "bundleManager/ExtensionAbilityInfo:Other".to_owned(),
        }];
        assert!(!hover_links_equal_resolved(&native, &wrong_member));
    }

    #[test]
    fn class_owner_span_uses_the_declared_name_not_an_extends_clause() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("components.d.ts");
        std::fs::write(
            &path,
            "class Child extends Owner {\n  child(): void;\n}\n\nclass Owner {\n  member(): void;\n}\n",
        )
        .expect("write classes");
        let owner_member = [HoverLink {
            label: "member".to_owned(),
            target: "Owner#member".to_owned(),
        }];
        let owner_line = [HoverLink {
            label: "member".to_owned(),
            target: format!("file://{}#L6", path.display()),
        }];
        assert!(hover_links_equal_resolved(&owner_line, &owner_member));
        let child_member = [HoverLink {
            label: "member".to_owned(),
            target: "Child#member".to_owned(),
        }];
        assert!(!hover_links_equal_resolved(&owner_line, &child_member));
        let child_line = [HoverLink {
            label: "child".to_owned(),
            target: format!("file://{}#L2", path.display()),
        }];
        let child_owner = [HoverLink {
            label: "child".to_owned(),
            target: "Child#child".to_owned(),
        }];
        let owner_as_child = [HoverLink {
            label: "child".to_owned(),
            target: "Owner#child".to_owned(),
        }];
        assert!(hover_links_equal_resolved(&child_line, &child_owner));
        assert!(!hover_links_equal_resolved(&child_line, &owner_as_child));
    }

    #[test]
    fn exported_class_owner_span_covers_its_member() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("@ohos.arkui.UIContext.d.ts");
        std::fs::write(
            &path,
            "export class UIContext {\n  getPromptAction(): void;\n}\n\nexport class Other {\n  getPromptAction(): void;\n}\n",
        )
        .expect("write exported classes");
        let member = [HoverLink {
            label: "getPromptAction".to_owned(),
            target: format!("file://{}#L2", path.display()),
        }];
        let owner = [HoverLink {
            label: "getPromptAction".to_owned(),
            target: "UIContext#getPromptAction".to_owned(),
        }];
        assert!(hover_links_equal_resolved(&member, &owner));
        let other_member = [HoverLink {
            label: "getPromptAction".to_owned(),
            target: format!("file://{}#L6", path.display()),
        }];
        assert!(!hover_links_equal_resolved(&other_member, &owner));
    }

    #[test]
    fn equivalent_jsdoc_and_markdown_link_spellings_render_the_same_body() {
        let official = "Use [WithTheme]{@link WithTheme} and {@link SourceType|the source type}.";
        let native = "Use [WithTheme](file:///sdk/with_theme.d.ts#L9) and the source type.";
        assert!(hover_body_equal(official, native));
    }

    #[test]
    fn escaped_fences_and_repeated_sentences_are_representational() {
        assert!(hover_body_equal_ignoring_code_escapes(
            "Example:\n\n\\`\\`\\`ets\nlet x = 1;\n\\`\\`\\`",
            "Example:\n\n```ets\nlet x = 1;\n```"
        ));
        assert!(hover_body_equal_ignoring_duplicate_paragraphs(
            "The anchor component.\n\nAnother sentence.",
            "The anchor component\n\nAnother sentence"
        ));
        assert!(hover_body_equal_ignoring_duplicate_paragraphs(
            "The anchor component.The anchor component.The anchor component.",
            "The anchor component."
        ));
    }

    #[test]
    fn link_normalization_does_not_hide_different_documentation_text() {
        assert!(!hover_body_equal(
            "Sets the text size.",
            "[Sets](file:///sdk/text.d.ts#L1) the font size."
        ));
    }

    #[test]
    fn link_normalization_preserves_different_labels_and_destinations() {
        assert!(!hover_body_equal(
            "[first](file:///sdk/a.d.ts#L1)",
            "[second](file:///sdk/a.d.ts#L1)"
        ));
        assert!(!hover_links_equal(
            &[HoverLink {
                label: "WithTheme".to_owned(),
                target: "file:///sdk/with_theme.d.ts#L9".to_owned(),
            }],
            &[HoverLink {
                label: "WithTheme".to_owned(),
                target: "file:///sdk/unrelated.d.ts#L9".to_owned(),
            }]
        ));
        assert!(hover_links_equal(
            &[HoverLink {
                label: "WithTheme".to_owned(),
                target: "WithTheme".to_owned(),
            }],
            &[HoverLink {
                label: "WithTheme".to_owned(),
                target: "file:///sdk/with_theme.d.ts#L9".to_owned(),
            }]
        ));
        assert!(!hover_links_equal(
            &[HoverLink {
                label: "WidgetFactory".to_owned(),
                target: "WidgetFactory".to_owned(),
            }],
            &[HoverLink {
                label: "WidgetFactory".to_owned(),
                target: "file:///sdk/widget.d.ts#L99".to_owned(),
            }]
        ));
    }

    #[test]
    fn equivalent_tag_link_spellings_normalize_to_the_same_set_entry() {
        assert_eq!(
            normalize_hover_tag("@param value - See [WithTheme]{@link WithTheme}."),
            normalize_hover_tag("@param value - See [WithTheme](file:///sdk#L9).")
        );
    }

    #[test]
    fn tag_projection_folds_only_metadata_spellings() {
        assert_eq!(
            normalize_hover_tag("@param [options] - Title options. [since 11]"),
            normalize_hover_tag("@param options - Title options.")
        );
        assert_eq!(
            normalize_hover_tag("@param callback The callback."),
            normalize_hover_tag("@param callback - The callback.")
        );
        assert_eq!(
            normalize_hover_tag("@since 7"),
            normalize_hover_tag("@since 11")
        );
        for metadata in [
            "@returns",
            "@type { ?Length }",
            "@syscap SystemCapability.ArkUI.ArkUI.Full",
            "@FaAndStageModel",
        ] {
            assert_eq!(normalize_hover_tag(metadata), "", "{metadata}");
        }
        assert_eq!(
            normalize_hover_tag(
                "@param value - Combined with the [clip]{@link CommonMethod#clip }\nattribute."
            ),
            normalize_hover_tag(
                "@param value - Combined with the [clip](file:///sdk/common.d.ts#L1) attribute."
            )
        );
    }

    #[test]
    fn tag_projection_keeps_reader_facing_text_differences() {
        assert_ne!(
            normalize_hover_tag("@param value - Old text."),
            normalize_hover_tag("@param value - Current text.")
        );
        assert_ne!(
            normalize_hover_tag("@deprecated use another API"),
            normalize_hover_tag("@deprecated removed without replacement")
        );
    }

    #[test]
    fn hover_code_representation_accepts_only_reversible_protocol_wrappers() {
        assert_eq!(
            hover_code_representation(
                "import DemoViewModel from \"../viewmodel/DemoViewModel\"",
                "import DemoViewModel",
            ),
            Some("hover-code-import-specifier")
        );
        assert_eq!(
            hover_code_representation("namespace media", "(alias) namespace media import media"),
            Some("hover-code-reference-wrapper")
        );
        assert_eq!(
            hover_code_representation("Color.White", "(enum member) Color.White"),
            Some("hover-code-reference-wrapper")
        );
        assert_eq!(
            hover_code_representation("@Component struct HomeView", "struct HomeView"),
            Some("hover-code-native-declaration-detail")
        );
        assert_eq!(
            hover_code_representation(
                "interface GestureEvent extends BaseEvent",
                "interface GestureEvent",
            ),
            Some("hover-code-native-declaration-detail")
        );
        assert_eq!(
            hover_code_representation(
                "function HomeViewBuilder()",
                "function HomeViewBuilder(): void",
            ),
            Some("hover-code-native-declaration-detail")
        );
        assert_eq!(
            hover_code_representation(
                "function $r(value: string): Resource\n$r(value: string): Resource",
                "function $r(value: string): Resource",
            ),
            Some("hover-code-duplicate-signature")
        );
        assert!(hover_code_equal(
            "(enum member) Mood.Glad = 'happy'",
            "(enum member) Mood.Glad = \"happy\"",
        ));
    }

    #[test]
    fn hover_code_representation_keeps_real_contract_differences_substantive() {
        assert_eq!(
            hover_code_representation("interface A extends B", "interface A extends C"),
            None
        );
        assert_eq!(
            hover_code_representation(
                "const Row: RowInterface\n(options?: RowOptions): RowAttribute\n\
                 (options?: RowOptions | RowOptionsV2): RowAttribute",
                "const Row: RowInterface\n\
                 const Row: RowInterface\n\
                 (options?: RowOptions) => RowAttribute (+2 overloads)",
            ),
            None,
            "a different overload count is not a representation"
        );
    }

    #[test]
    fn callable_aggregate_uses_base_count_and_first_signature() {
        assert_eq!(
            hover_code_representation(
                "const Navigation: NavigationInterface\n\
                 (): NavigationAttribute\n\
                 (pathInfos: NavPathStack): NavigationAttribute\n\
                 (pathInfos: NavPathStack, homeDestination: HomePathInfo): NavigationAttribute",
                "const Navigation: NavigationInterface\n\
                 const Navigation: NavigationInterface\n\
                 () => NavigationAttribute (+2 overloads)",
            ),
            Some("hover-code-callable-aggregate")
        );
        assert_eq!(
            hover_code_representation(
                "const Stack: StackInterface\n(options?: StackOptions): StackAttribute",
                "const Stack: StackInterface\n\
                 const Stack: StackInterface\n\
                 (options?: StackOptions) => StackAttribute",
            ),
            Some("hover-code-callable-aggregate")
        );
    }

    #[test]
    fn hover_empty_shapes_are_semantically_empty_but_distinguishable() {
        let null = hover_view(&serde_json::json!(null));
        let empty_array = hover_view(&serde_json::json!({"contents": []}));
        assert!(null.empty && empty_array.empty);
        assert_ne!(null.empty_form, empty_array.empty_form);
        let text = hover_view(&serde_json::json!({"contents": "hello"}));
        assert!(!text.empty);
        assert_eq!(text.documentation, "hello");
    }

    #[test]
    fn completion_view_trims_labels_and_prefers_insert_text() {
        let view = completion_view(&serde_json::json!({
            "isIncomplete": true,
            "items": [
                {"label": "DemoItem\n", "insertText": "DemoItem"},
                {"label": "withEdit", "textEdit": {"range": {"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 4}}, "newText": "edited"}},
            ]
        }));
        assert!(view.is_incomplete);
        assert_eq!(view.items[0].label, "DemoItem");
        assert_eq!(view.items[0].insertion_text(), "DemoItem");
        assert_eq!(view.items[1].insertion_text(), "withEdit");
        assert!(view.items[1].text_edit.is_some());
    }

    #[test]
    fn text_edits_apply_in_utf16_units() {
        let document = "a\nconst name = 'x';\n";
        let edit = TextEdit {
            range: Range {
                start: Position {
                    line: 1,
                    character: 6,
                },
                end: Position {
                    line: 1,
                    character: 10,
                },
            },
            new_text: "title".to_owned(),
        };
        assert_eq!(
            apply_text_edits(document, &[edit], "utf-16").unwrap(),
            "a\nconst title = 'x';\n"
        );
        // A surrogate pair occupies two UTF-16 units but one scalar.
        let emoji_document = "\u{1F600}abc";
        let edit = TextEdit {
            range: Range {
                start: Position {
                    line: 0,
                    character: 3,
                },
                end: Position {
                    line: 0,
                    character: 4,
                },
            },
            new_text: "X".to_owned(),
        };
        assert_eq!(
            apply_text_edits(emoji_document, &[edit], "utf-16").unwrap(),
            "\u{1F600}aXc"
        );
        let inside_surrogate = Range {
            start: Position {
                line: 0,
                character: 1,
            },
            end: Position {
                line: 0,
                character: 1,
            },
        };
        assert_eq!(
            apply_text_edits(
                emoji_document,
                &[TextEdit {
                    range: inside_surrogate,
                    new_text: String::new(),
                }],
                "utf-16"
            ),
            Err(EditError::InvalidPosition)
        );
    }

    #[test]
    fn overlapping_text_edits_are_rejected() {
        let document = "0123456789";
        let edits = [
            TextEdit {
                range: Range {
                    start: Position {
                        line: 0,
                        character: 2,
                    },
                    end: Position {
                        line: 0,
                        character: 6,
                    },
                },
                new_text: "a".to_owned(),
            },
            TextEdit {
                range: Range {
                    start: Position {
                        line: 0,
                        character: 5,
                    },
                    end: Position {
                        line: 0,
                        character: 8,
                    },
                },
                new_text: "b".to_owned(),
            },
        ];
        assert_eq!(
            apply_text_edits(document, &edits, "utf-16"),
            Err(EditError::Overlapping)
        );
    }

    #[test]
    fn diagnostic_items_are_projected_on_item_fields_only() {
        let items = diagnostic_items(&serde_json::json!({
            "kind": "full",
            "resultId": "server-local-token",
            "items": [{
                "code": 6133,
                "source": "tsCheck",
                "severity": 2,
                "range": {"start": {"line": 23, "character": 10}, "end": {"line": 23, "character": 17}},
                "message": "'scrollY' is declared but its value is never read."
            }]
        }));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].code, "6133");
        assert_eq!(items[0].source, "tsCheck");
        assert_eq!(items[0].severity, Some(2));
        assert_eq!(items[0].range.unwrap().start.line, 23);
    }

    #[test]
    fn symbol_tree_is_flattened_with_the_default_file_and_children() {
        let entries = symbol_entries(
            &serde_json::json!([
                {"name": "DemoPage", "kind": 5, "range": {"start": {"line": 23, "character": 14}, "end": {"line": 40, "character": 1}}, "selectionRange": {"start": {"line": 23, "character": 14}, "end": {"line": 23, "character": 19}},
                 "children": [{"name": "build", "kind": 6, "range": {"start": {"line": 30, "character": 2}, "end": {"line": 33, "character": 3}}, "selectionRange": {"start": {"line": 30, "character": 2}, "end": {"line": 30, "character": 7}}}]}
            ]),
            Some("entry/src/main/ets/view/DemoComponent.ets"),
            Some("/workspace/project"),
        );
        assert_eq!(entries.len(), 2);
        assert!(
            entries
                .iter()
                .all(|entry| entry.file.path == "entry/src/main/ets/view/DemoComponent.ets")
        );
        let build = entries.iter().find(|entry| entry.name == "build").unwrap();
        assert_eq!(build.start.unwrap().line, 30);
        assert!(!build.flat);
    }
}
