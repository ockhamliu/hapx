// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Code Linter report normalization and human rendering.
//!
//! The linter owns the findings; this module turns its report into the shared
//! Cargo/rustc-style block (`arkts_lsp::check::render`) so `hapx lint` and
//! `hapx check` render a diagnostic the same way. It never re-runs a rule,
//! never invents a severity or a range, and never treats a machine report as
//! human text: `--json`/`--jq` still format the linter's document unchanged.
//!
//! # The report contract
//!
//! Code Linter's `--format json` writes an array of file groups (DevEco's
//! `JsonFormatter`):
//!
//! ```json
//! [{"filePath": "entry/src/main/ets/pages/Index.ets",
//!   "messages": [{"line": 2, "column": 3, "severity": "error",
//!                 "message": "Unexpected any.", "rule": "@typescript-eslint/no-explicit-any"}]}]
//! ```
//!
//! A flat row (`file`/`line`/`column`/`ruleName`/`message`) is the other
//! accepted shape; both normalize to one finding per message. `severity` is
//! Code Linter's spelling (`error`, `warn`, `suggestion`, `off`, or its numeric
//! 2/1/3/0 equivalent) and maps onto the shared vocabulary (`error`,
//! `warning`, `information`, `hint`). An unknown spelling is kept verbatim and
//! claims no colour; a missing one leaves the title without a severity.
//!
//! Coordinates are **1-based lines and 1-based UTF-16 code-unit columns**: the
//! linter is ESLint-derived, whose `loc` columns are UTF-16 code units. The
//! current report carries no end position, so the block marks only the start
//! with a single caret; an end position is honored when a report has one.
//!
//! The excerpt is read from the file **after** the linter ran, so `--fix` can
//! move the text the report described. A missing/unreadable file, an
//! out-of-range position or a start that is not a character boundary falls back
//! to the position-only block the shared renderer documents. Additional report
//! fields are printed after the block as indented `key: value` lines rather
//! than dropped, and they are escaped so they cannot inject terminal control
//! sequences.

use std::{
    borrow::Cow,
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Result, bail};
use arkts_lsp::check::excerpt::{DiagnosticSpan, SourceExcerpt, SourcePosition};
use arkts_lsp::check::render::{DiagnosticBlock, RenderOptions, render_diagnostic};
use arkts_lsp::text::LineIndex;
use serde_json::{Map, Value};

use crate::{output, output::JsonOutput};

/// One normalized finding, independent of the report shape it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Finding {
    /// Project-relative display path (the report's spelling when it lies
    /// outside the project).
    display_path: String,
    /// Absolute or project-joined path used to read the excerpt.
    read_path: Option<PathBuf>,
    line: u32,
    column: u32,
    end: Option<(u32, u32)>,
    /// The shared vocabulary spelling, an unknown raw spelling, or empty when
    /// the report carried none.
    severity: String,
    rule: String,
    message: String,
    /// Report fields this module does not interpret, in document order.
    extra: Vec<(String, String)>,
}

/// A file read once per lint report.
struct LoadedSource {
    text: String,
    index: LineIndex,
}

/// The per-report source cache: two findings in one file read it once.
#[derive(Default)]
struct Sources {
    cache: HashMap<PathBuf, Option<LoadedSource>>,
}

impl Sources {
    fn new() -> Sources {
        Sources::default()
    }

    fn load(&mut self, path: &Path) -> Option<&LoadedSource> {
        self.cache
            .entry(path.to_path_buf())
            .or_insert_with(|| {
                fs::read_to_string(path).ok().map(|text| LoadedSource {
                    index: LineIndex::new(&text),
                    text,
                })
            })
            .as_ref()
    }
}

/// Format one Code Linter report.
///
/// `structured` is the requested machine output; when it is present the raw
/// document is formatted exactly as before and the normalization never runs. A
/// malformed document still falls back to the raw text in human mode and is an
/// error in machine mode. `root` is the project root: the linter runs there, so
/// relative report paths resolve against it and in-project absolute paths are
/// displayed relative to it.
pub(super) fn format_lint_report(
    text: &str,
    structured: Option<JsonOutput>,
    limit: usize,
    root: &Path,
    color: bool,
) -> Result<String> {
    let parsed = serde_json::from_str::<Value>(text);
    match (parsed, structured) {
        // Never treat a malformed lint report as structured output.
        (Err(_), Some(_)) => {
            bail!("lint report is not valid JSON; cannot produce structured output")
        }
        (Err(_), None) => Ok(text.to_owned()),
        (Ok(value), Some(output)) => output.format(&value),
        (Ok(value), None) => match normalize(&value, root) {
            Some(findings) => Ok(render_findings(&findings, limit, color)),
            // An object report is not a shape this command understands; the
            // raw text stays the honest human rendering.
            None => Ok(text.to_owned()),
        },
    }
}

/// Flatten the report into findings; `None` means the document is not a report
/// array at all. Non-object rows are ignored, as before, but still count as
/// matched rows only through their absence of findings.
fn normalize(value: &Value, root: &Path) -> Option<Vec<Finding>> {
    let rows = value.as_array()?;
    let mut findings = Vec::new();
    for row in rows {
        let Some(object) = row.as_object() else {
            continue;
        };
        if let Some(messages) = object.get("messages").and_then(Value::as_array) {
            let file = text_field(object, &["filePath", "file"]).unwrap_or_default();
            for message in messages {
                if let Some(message) = message.as_object() {
                    findings.push(finding(&file, message, Some(object), root));
                }
            }
        } else {
            findings.push(finding("", object, None, root));
        }
    }
    Some(findings)
}

/// One finding from one message object. `file` is the enclosing group's path
/// when the report is grouped; `group` carries fields that belong to the file
/// rather than to the message.
fn finding(
    file: &str,
    object: &Map<String, Value>,
    group: Option<&Map<String, Value>>,
    root: &Path,
) -> Finding {
    let file = if file.is_empty() {
        text_field(object, &["file", "filePath"]).unwrap_or_default()
    } else {
        file.to_owned()
    };
    let (display_path, read_path) = paths(&file, root);
    let mut extra = Vec::new();
    collect_extra(object, MESSAGE_KEYS, &mut extra);
    if let Some(group) = group {
        collect_extra(group, GROUP_KEYS, &mut extra);
    }
    Finding {
        display_path,
        read_path,
        line: number_field(object, &["line"]).unwrap_or(0),
        column: number_field(object, &["column"]).unwrap_or(0),
        end: number_field(object, &["endLine"])
            .zip(number_field(object, &["endColumn"]))
            .filter(|(line, column)| *line > 0 && *column > 0),
        severity: severity_field(object.get("severity")),
        rule: text_field(object, &["ruleName", "ruleId", "rule"]).unwrap_or_default(),
        message: text_field(object, &["message"]).unwrap_or_default(),
        extra,
    }
}

/// The display spelling and the path to read.
///
/// The display path is project-relative for a report path inside the project,
/// unchanged for one outside it, and the joined path is what the excerpt reader
/// opens.
fn paths(reported: &str, root: &Path) -> (String, Option<PathBuf>) {
    if reported.is_empty() {
        return (String::new(), None);
    }
    let path = Path::new(reported);
    if path.is_absolute() {
        if let Ok(relative) = path.strip_prefix(root) {
            return (slash_path(relative), Some(path.to_path_buf()));
        }
        return (slash_path(path), Some(path.to_path_buf()));
    }
    let relative = path.strip_prefix(".").unwrap_or(path);
    let display = slash_path(relative);
    // The linter runs in the project root, and so does `hapx lint`.
    let read = if relative.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(relative)
    };
    (display, Some(read))
}

fn slash_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// The keys this module consumes; anything else is preserved as a detail line.
const MESSAGE_KEYS: &[&str] = &[
    "file",
    "filePath",
    "line",
    "column",
    "endLine",
    "endColumn",
    "severity",
    "ruleName",
    "ruleId",
    "rule",
    "message",
];
const GROUP_KEYS: &[&str] = &["filePath", "file", "messages"];

fn collect_extra(
    object: &Map<String, Value>,
    consumed: &[&str],
    extra: &mut Vec<(String, String)>,
) {
    for (key, value) in object {
        if !consumed.contains(&key.as_str()) {
            extra.push((key.clone(), detail_value(value)));
        }
    }
}

fn text_field(object: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| match object.get(*key) {
        // A present-but-empty spelling is not a value; the next alias may
        // carry the real one.
        Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
        Some(Value::Number(number)) => Some(number.to_string()),
        _ => None,
    })
}

fn number_field(object: &Map<String, Value>, keys: &[&str]) -> Option<u32> {
    keys.iter().find_map(|key| match object.get(*key) {
        Some(Value::Number(number)) => number.as_u64().and_then(|value| u32::try_from(value).ok()),
        Some(Value::String(text)) => text.trim().parse::<u32>().ok(),
        _ => None,
    })
}

/// The shared renderer's severity vocabulary, from Code Linter's spelling.
///
/// The linter's own strings are `error`/`warn`/`suggestion`/`off` and its
/// numeric form is `2`/`1`/`3`/`0`; anything else is returned verbatim so the
/// block can show the fact without claiming a colour it does not have.
fn severity_field(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => severity_name(text),
        Some(Value::Number(number)) => match number.as_u64() {
            Some(2) => "error".to_owned(),
            Some(1) => "warning".to_owned(),
            Some(3) => "information".to_owned(),
            Some(0) => "off".to_owned(),
            _ => number.to_string(),
        },
        _ => String::new(),
    }
}

fn severity_name(text: &str) -> String {
    match text.to_ascii_lowercase().as_str() {
        "error" => "error".to_owned(),
        "warn" | "warning" => "warning".to_owned(),
        "suggestion" | "info" | "information" => "information".to_owned(),
        "hint" => "hint".to_owned(),
        // `off` and an unknown spelling stay themselves: the block shows the
        // report's fact and claims no severity colour.
        _ => text.to_owned(),
    }
}

/// Render the capped findings through the shared block formatter.
fn render_findings(findings: &[Finding], limit: usize, color: bool) -> String {
    let matched = findings.len();
    let shown = findings.iter().take(limit).collect::<Vec<_>>();
    let options = RenderOptions {
        color,
        ..RenderOptions::default()
    };
    let mut sources = Sources::new();
    let mut out = String::new();
    for (index, finding) in shown.iter().enumerate() {
        let facts = finding
            .read_path
            .as_deref()
            .and_then(|path| sources.load(path).map(|source| (source, finding)))
            .and_then(|(source, finding)| source_facts(source, finding));
        let (span, excerpt) = match facts {
            Some((span, excerpt)) => (Some(span), excerpt),
            None => (None, None),
        };
        if index > 0 {
            out.push('\n');
        }
        let block = DiagnosticBlock {
            severity: &finding.severity,
            rule: Cow::Borrowed(&finding.rule),
            message: &finding.message,
            path: &finding.display_path,
            line: finding.line,
            column: finding.column,
            span: span.as_ref(),
            excerpt: excerpt.as_ref(),
            label: None,
        };
        out.push_str(&render_diagnostic(&block, &options));
        for (key, value) in &finding.extra {
            out.push_str(&format!("  {key}: {value}\n"));
        }
    }
    if let Some(notice) = output::limit_notice(shown.len(), matched, "finding", false) {
        out.push_str(&notice);
    } else if matched == 0 {
        out.push_str("No lint findings.\n");
    }
    out
}

/// The start/end range and the bounded excerpt of one finding.
///
/// The range is built only from positions the file really contains: the
/// reported line must exist and the 1-based UTF-16 column must be inside the
/// line or at its end. A missing or invalid end marks the start alone (a
/// zero-width range, one caret) instead of inventing a span.
fn source_facts(
    source: &LoadedSource,
    finding: &Finding,
) -> Option<(DiagnosticSpan, Option<SourceExcerpt>)> {
    let (start_offset, start_line, start_column) = position(source, finding.line, finding.column)?;
    let (end_offset, end_line, end_column) = finding
        .end
        .and_then(|(line, column)| position(source, line, column))
        .filter(|(offset, _, _)| *offset >= start_offset)
        .unwrap_or((start_offset, start_line, start_column));
    let span = DiagnosticSpan {
        start: SourcePosition {
            offset: start_offset,
            line: start_line,
            column: start_column,
        },
        end: SourcePosition {
            offset: end_offset,
            line: end_line,
            column: end_column,
        },
    };
    let excerpt = SourceExcerpt::build(&finding.display_path, &source.text, &source.index, [span]);
    Some((span, excerpt))
}

/// The byte offset of a 1-based line and 1-based UTF-16 column, when the text
/// contains exactly that position.
///
/// A column inside a surrogate pair, past the line's end, or on a line the
/// index cannot vouch for is `None`; the caller then shows no source range.
fn position(source: &LoadedSource, line: u32, column: u32) -> Option<(u32, u32, u32)> {
    if line == 0 || column == 0 {
        return None;
    }
    let line_text = source.index.line_text(&source.text, line - 1)?;
    let line_start = u32::from(source.index.line_start(line - 1)?) as usize;
    let target = column - 1;
    let mut utf16 = 0u32;
    for (index, character) in line_text.char_indices() {
        if utf16 == target {
            return Some(((line_start + index) as u32, line, column));
        }
        if utf16 > target {
            return None;
        }
        utf16 += character.len_utf16() as u32;
    }
    if utf16 == target {
        Some(((line_start + line_text.len()) as u32, line, column))
    } else {
        None
    }
}

/// A preserved field's text: control characters are escaped so a report value
/// cannot move the cursor or inject a style.
fn detail_value(value: &Value) -> String {
    let text = value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string());
    text.chars()
        .map(|character| {
            if character.is_control() {
                format!("\\u{{{:x}}}", character as u32)
            } else {
                character.to_string()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use super::*;

    struct Fixture {
        directory: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Fixture {
            Fixture {
                directory: tempfile::tempdir().unwrap(),
            }
        }

        fn root(&self) -> PathBuf {
            self.directory.path().to_path_buf()
        }

        fn write(&self, path: &str, text: &str) {
            let path = self.root().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
    }

    const INDEX_ETS: &str = "entry/src/main/ets/pages/Index.ets";

    fn real_report() -> String {
        format!(
            r#"[{{"filePath":"{INDEX_ETS}","messages":[
                {{"line":2,"column":11,"severity":"error","message":"Unexpected any. Specify a different type.","rule":"@typescript-eslint/no-explicit-any"}},
                {{"line":3,"column":1,"severity":"warn","message":"Unused variable.","rule":"@typescript-eslint/no-unused-vars"}}
            ]}}]"#
        )
    }

    fn format(text: &str, limit: usize, fixture: &Fixture) -> String {
        format_lint_report(text, None, limit, &fixture.root(), false).unwrap()
    }

    #[test]
    fn the_real_grouped_report_renders_shared_blocks_with_severity_and_rule() {
        let fixture = Fixture::new();
        fixture.write(
            INDEX_ETS,
            "const kept = 1;\nconst x: any = 2;\nconst unused = 3;\n",
        );
        let text = format(&real_report(), 100, &fixture);
        assert!(
            text.contains("error[@typescript-eslint/no-explicit-any]"),
            "{text}"
        );
        assert!(
            text.contains("warning[@typescript-eslint/no-unused-vars]"),
            "{text}"
        );
        assert!(text.contains(&format!("--> {INDEX_ETS}:2:11")), "{text}");
        assert!(text.contains("2 | const x: any = 2;"), "{text}");
        assert!(text.contains('^'), "the start is marked: {text}");
        assert!(!text.contains('\u{1b}'), "color is off: {text:?}");
    }

    #[test]
    fn the_flat_compatibility_shape_still_renders() {
        let fixture = Fixture::new();
        fixture.write(INDEX_ETS, "const x = 1;\n");
        let text = format(
            r#"[{"file":"entry/src/main/ets/pages/Index.ets","line":1,"column":7,"ruleName":"example","message":"fix this"}]"#,
            100,
            &fixture,
        );
        // A flat row carries no severity: the title claims none.
        assert!(text.starts_with("example: fix this\n"), "{text}");
        assert!(text.contains("--> entry/src/main/ets/pages/Index.ets:1:7"));
        assert!(text.contains("1 | const x = 1;"));
    }

    #[test]
    fn a_missing_end_marks_only_the_reliable_start() {
        let fixture = Fixture::new();
        fixture.write(INDEX_ETS, "const x: any = 1;\n");
        let text = format(
            r#"[{"filePath":"entry/src/main/ets/pages/Index.ets","messages":[{"line":1,"column":10,"severity":"error","message":"bad","rule":"r"}]}]"#,
            100,
            &fixture,
        );
        // One caret, not a range invented from the message length.
        assert_eq!(text.matches('^').count(), 1, "{text}");
        assert!(text.contains("       ^") || text.contains(" ^"), "{text}");
    }

    #[test]
    fn an_end_range_is_honored_when_the_report_has_one() {
        let fixture = Fixture::new();
        fixture.write(INDEX_ETS, "abcdefgh\nfgh\n");
        let text = format(
            r#"[{"file":"entry/src/main/ets/pages/Index.ets","line":1,"column":5,"endLine":1,"endColumn":9,"severity":"error","ruleName":"r","message":"bad"}]"#,
            100,
            &fixture,
        );
        assert!(
            text.contains(&format!("  | {}^^^^", " ".repeat(4))),
            "{text}"
        );
    }

    #[test]
    fn a_missing_line_or_column_is_not_rendered_as_a_zero_position() {
        let fixture = Fixture::new();
        fixture.write(INDEX_ETS, "const x = 1;\n");
        // Grouped report without coordinates: the file is shown, no `:0:0`.
        let grouped = format(
            r#"[{"filePath":"entry/src/main/ets/pages/Index.ets","messages":[{"severity":"error","message":"bad","rule":"r"}]}]"#,
            100,
            &fixture,
        );
        assert!(!grouped.contains("0:0"), "{grouped}");
        assert!(
            grouped.contains("--> entry/src/main/ets/pages/Index.ets\n"),
            "{grouped}"
        );
        assert!(
            grouped.contains("the report carries no usable position; only the file is shown"),
            "{grouped}"
        );
        // Flat report without coordinates behaves the same.
        let flat = format(
            r#"[{"file":"entry/src/main/ets/pages/Index.ets","message":"bad","ruleName":"r"}]"#,
            100,
            &fixture,
        );
        assert!(!flat.contains("0:0"), "{flat}");
        assert!(
            flat.contains("the report carries no usable position; only the file is shown"),
            "{flat}"
        );
    }

    #[test]
    fn a_missing_file_keeps_the_reported_line_and_column() {
        let fixture = Fixture::new();
        let text = format(
            r#"[{"line":2,"column":3,"severity":"error","message":"bad","ruleName":"r"}]"#,
            100,
            &fixture,
        );
        assert!(text.contains("--> 2:3\n"), "{text}");
        assert!(
            text.contains("the report carries no file path; only the reported position is shown"),
            "{text}"
        );
        assert!(
            !text.contains("--> :"),
            "no empty path is fabricated: {text}"
        );
    }

    #[test]
    fn a_leading_non_object_row_does_not_consume_the_limit() {
        let fixture = Fixture::new();
        fixture.write(INDEX_ETS, "const x: any = 1;\n");
        // Non-object rows are not findings, so they no longer consume the cap:
        // the change is intentional (findings, not file groups, are capped)
        // and pinned here.
        let text = format(
            r#"[null,{"file":"entry/src/main/ets/pages/Index.ets","line":1,"column":10,"severity":"error","message":"bad","ruleName":"r"}]"#,
            1,
            &fixture,
        );
        assert!(text.contains("error[r]: bad"), "{text}");
        assert!(!text.contains("not shown"), "{text}");
    }

    #[test]
    fn a_report_with_info_and_comment_only_rows_still_renders_the_findings() {
        let fixture = Fixture::new();
        fixture.write(INDEX_ETS, "const x: any = 1;\n");
        let text = format(
            r#"[{"filePath":"entry/src/main/ets/pages/Index.ets","messages":[]},
                {"filePath":"entry/src/main/ets/pages/Index.ets","errCount":1,"messages":[{"line":1,"column":10,"severity":"error","message":"bad","rule":"r"}]}]"#,
            100,
            &fixture,
        );
        assert_eq!(text.matches("error[r]").count(), 1, "{text}");
        assert!(
            text.contains("  errCount: 1\n"),
            "the group detail is preserved: {text}"
        );
    }

    #[test]
    fn a_missing_file_keeps_the_finding_and_says_the_path_is_missing() {
        let fixture = Fixture::new();
        let text = format(
            r#"[{"message":"orphan finding","ruleName":"r","severity":"warn"}]"#,
            100,
            &fixture,
        );
        assert!(text.contains("warning[r]: orphan finding"), "{text}");
        assert!(text.contains("the report carries no file path"), "{text}");
        assert!(!text.contains("--> "), "no invented location: {text}");
    }

    #[test]
    fn a_missing_source_or_out_of_range_position_degrades_without_panicking() {
        let fixture = Fixture::new();
        fixture.write(INDEX_ETS, "const x = 1;\n");
        for report in [
            // The file exists, the line does not.
            r#"[{"file":"entry/src/main/ets/pages/Index.ets","line":99,"column":1,"severity":"error","message":"bad","ruleName":"r"}]"#.to_owned(),
            // The file does not exist.
            r#"[{"file":"entry/src/main/ets/pages/Missing.ets","line":1,"column":1,"severity":"error","message":"bad","ruleName":"r"}]"#.to_owned(),
            // The column is past the line end.
            r#"[{"file":"entry/src/main/ets/pages/Index.ets","line":1,"column":999,"severity":"error","message":"bad","ruleName":"r"}]"#.to_owned(),
            // A zero line/column is not a 1-based position.
            r#"[{"file":"entry/src/main/ets/pages/Index.ets","line":0,"column":0,"severity":"error","message":"bad","ruleName":"r"}]"#.to_owned(),
        ] {
            let text = format(&report, 100, &fixture);
            assert!(text.contains("error[r]: bad"), "{report}\n{text}");
            assert!(
                text.contains("no usable source range")
                    || text.contains("source excerpt unavailable")
                    || text.contains("no usable position"),
                "{report}\n{text}"
            );
            assert!(!text.contains("panic"), "{text}");
        }
    }

    #[test]
    fn unicode_and_a_tab_align_the_caret_on_display_cells() {
        let fixture = Fixture::new();
        fixture.write(INDEX_ETS, "\tconst 值 = '😀';\n");
        let text = format(
            r#"[{"file":"entry/src/main/ets/pages/Index.ets","line":1,"column":16,"severity":"error","message":"bad","ruleName":"r"}]"#,
            100,
            &fixture,
        );
        assert!(text.contains("1 |"), "{text}");
        assert!(text.contains("const 值 = '😀';"), "{text}");
        assert_eq!(text.matches('^').count(), 1, "{text}");
    }

    #[test]
    fn an_unknown_severity_is_kept_verbatim_without_a_colour_claim() {
        let fixture = Fixture::new();
        let text = format_lint_report(
            r#"[{"file":"entry/src/main/ets/pages/Index.ets","line":1,"column":1,"severity":"fatal","message":"bad","ruleName":"r"}]"#,
            None,
            100,
            &fixture.root(),
            true,
        )
        .unwrap();
        assert!(text.contains("fatal[r]: bad"), "{text}");
        // The title is bold like every block title, but no severity colour is
        // claimed for a spelling the vocabulary does not know.
        for code in [31, 33, 36, 35] {
            assert!(
                !text.contains(&format!("\u{1b}[{code}m")),
                "no severity colour for an unknown spelling: {text:?}"
            );
        }
    }

    #[test]
    fn known_severities_use_the_shared_colours() {
        let fixture = Fixture::new();
        fixture.write(INDEX_ETS, "x\n");
        let report = |severity: &str| {
            format!(
                r#"[{{"file":"entry/src/main/ets/pages/Index.ets","line":1,"column":1,"severity":"{severity}","message":"m","ruleName":"r"}}]"#
            )
        };
        for (spelling, code) in [
            ("error", 31),
            ("warn", 33),
            ("suggestion", 36),
            ("hint", 35),
        ] {
            let text =
                format_lint_report(&report(spelling), None, 100, &fixture.root(), true).unwrap();
            assert!(
                text.contains(&format!("\u{1b}[{code}m")),
                "{spelling} uses the shared severity colour: {text:?}"
            );
        }
    }

    #[test]
    fn additional_fields_are_preserved_and_escaped() {
        let fixture = Fixture::new();
        fixture.write(INDEX_ETS, "x\n");
        let text = format(
            r#"[{"file":"entry/src/main/ets/pages/Index.ets","line":1,"column":1,"severity":"error","message":"m","ruleName":"r","ruleSet":"@hw-stylistic","note":"a\u001b[31m b"}]"#,
            100,
            &fixture,
        );
        assert!(text.contains("  ruleSet: @hw-stylistic\n"), "{text}");
        assert!(text.contains("  note: a\\u{1b}[31m b\n"), "{text}");
        assert!(!text.contains('\u{1b}'), "{text:?}");
    }

    #[test]
    fn limit_caps_findings_and_zero_reports_what_it_hides() {
        let fixture = Fixture::new();
        fixture.write(INDEX_ETS, "a\nb\nc\n");
        let report = r#"[
            {"file":"entry/src/main/ets/pages/Index.ets","line":1,"column":1,"severity":"error","message":"a","ruleName":"r"},
            {"file":"entry/src/main/ets/pages/Index.ets","line":2,"column":1,"severity":"error","message":"b","ruleName":"r"},
            {"file":"entry/src/main/ets/pages/Index.ets","line":3,"column":1,"severity":"error","message":"c","ruleName":"r"}
        ]"#;
        let one = format(report, 1, &fixture);
        assert_eq!(one.matches("error[r]").count(), 1, "{one}");
        assert!(
            one.contains("2 more findings not shown (--limit)\n"),
            "{one}"
        );
        let zero = format(report, 0, &fixture);
        assert!(
            zero.starts_with("3 findings not shown (--limit)\n"),
            "{zero}"
        );
        assert!(!zero.contains("error[r]"), "{zero}");
    }

    #[test]
    fn an_empty_report_says_there_are_no_findings() {
        let fixture = Fixture::new();
        assert_eq!(format("[]", 100, &fixture), "No lint findings.\n");
        assert_eq!(
            format(r#"[null,"text"]"#, 100, &fixture),
            "No lint findings.\n"
        );
        assert_eq!(format("[]", 0, &fixture), "No lint findings.\n");
    }

    #[test]
    fn a_malformed_or_unrecognized_document_keeps_the_raw_text() {
        let fixture = Fixture::new();
        assert_eq!(format("not json", 100, &fixture), "not json");
        assert_eq!(
            format(r#"{"results":[]}"#, 100, &fixture),
            r#"{"results":[]}"#
        );

        let structured = JsonOutput::new(
            &[output::field("message", "string", "Rule message")],
            true,
            None,
            "lint",
        )
        .unwrap()
        .expect("--json requests structured output");
        let error = format_lint_report("not json", Some(structured), 100, &fixture.root(), false)
            .unwrap_err();
        assert!(error.to_string().contains("not valid JSON"));
    }

    #[test]
    fn a_machine_report_is_formatted_unchanged() {
        let fixture = Fixture::new();
        let document = real_report();
        let structured = JsonOutput::new(
            &[output::field("message", "string", "Rule message")],
            true,
            None,
            "lint",
        )
        .unwrap()
        .expect("--json requests structured output");
        let text =
            format_lint_report(&document, Some(structured), 1, &fixture.root(), false).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value, serde_json::from_str::<Value>(&document).unwrap());
        assert!(!text.contains('\u{1b}'), "{text:?}");
    }

    #[test]
    fn paths_outside_the_project_keep_their_reported_spelling() {
        let fixture = Fixture::new();
        #[cfg(unix)]
        let outside = "/elsewhere/App.ets";
        #[cfg(windows)]
        let outside = "C:/elsewhere/App.ets";
        let (display, read) = paths(outside, &fixture.root());
        assert_eq!(display, outside);
        assert_eq!(read, Some(PathBuf::from(outside)));
        let (display, read) = paths("./entry/A.ets", &fixture.root());
        assert_eq!(display, "entry/A.ets");
        assert_eq!(read, Some(fixture.root().join("entry/A.ets")));
        let (display, read) = paths("", &fixture.root());
        assert!(display.is_empty() && read.is_none());
    }
}
