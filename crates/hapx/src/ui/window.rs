//! Window discovery for `hapx ui window list` and the layout window scope
//!
//! `hidumper -s WindowManagerService` prints prose around a fixed-width table
//! and a focus line. This module owns the decision of where that table starts,
//! which rows are windows, which ones the default listing keeps, and which row
//! the device calls the focus window. Rendering the rows (table or JSON) is the
//! CLI adapter's output projection, not a model concern.

use std::{path::Path, str::FromStr as _};

use anyhow::{Context as _, Result, bail};

use crate::process;

/// The table and `--json` record order: the window id comes first so it
/// can be copied straight into `--window-id`.
pub(crate) const COLUMNS: [&str; 5] = ["WINDOW ID", "NAME", "DISPLAY ID", "PID", "TYPE"];

/// One row of the window table, in the column order [`COLUMNS`] declares.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Window {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) display_id: String,
    pub(crate) pid: String,
    pub(crate) kind: String,
}

impl Window {
    /// The numeric id `uitest dumpLayout -w` accepts.
    pub(crate) fn number(&self) -> Result<u32> {
        u32::from_str(&self.id).with_context(|| {
            format!(
                "window id \"{}\" from the device window list is not a number",
                self.id
            )
        })
    }

    fn values(&self) -> Vec<String> {
        vec![
            self.id.clone(),
            self.name.clone(),
            self.display_id.clone(),
            self.pid.clone(),
            self.kind.clone(),
        ]
    }
}

/// The window table plus every focus value the device reported.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Snapshot {
    pub(crate) windows: Vec<Window>,
    /// `Focus window:` carries a numeric window id (`GetFocusWindow()` in the
    /// device source), kept as reported. Several displays may each report one,
    /// and only a single resolvable id is a fact the caller may act on.
    pub(crate) focus_ids: Vec<String>,
}

impl Snapshot {
    /// Rows for `ui window list`.
    ///
    /// The default listing keeps the historical filter on the `TYPE` column
    /// (`1`); `--all` keeps every discovered window. Layout's `--all-windows`
    /// deliberately does not use this filter.
    pub(crate) fn rows(&self, all: bool) -> Vec<Vec<String>> {
        self.windows
            .iter()
            .filter(|window| all || window.kind == "1")
            .map(Window::values)
            .collect()
    }
}

/// The mechanism that reads the window table.
pub(crate) fn discovery_plan(hdc: &Path, serial: &str) -> process::CommandSpec {
    process::CommandSpec::new(hdc).args([
        "-t",
        serial,
        "shell",
        "hidumper",
        "-s",
        "WindowManagerService",
        "-a",
        "-a",
    ])
}

/// Parse the window table and focus lines out of `hidumper` output.
pub(crate) fn parse(raw: &str) -> Snapshot {
    let mut snapshot = Snapshot::default();
    let mut table = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(id) = trimmed.strip_prefix("Focus window:") {
            let id = id.trim();
            if !id.is_empty() {
                snapshot.focus_ids.push(id.to_owned());
            }
            continue;
        }
        if trimmed.starts_with("WindowName") {
            table = true;
            continue;
        }
        if !table || trimmed.is_empty() || trimmed.starts_with('-') {
            continue;
        }
        let fields = trimmed.split_whitespace().collect::<Vec<_>>();
        if fields.len() >= 5 {
            snapshot.windows.push(Window {
                id: fields[3].to_owned(),
                name: fields[0].to_owned(),
                display_id: fields[1].to_owned(),
                pid: fields[2].to_owned(),
                kind: fields[4].to_owned(),
            });
        }
    }
    snapshot
}

/// Resolve the device's focus window.
///
/// The caller must not treat an omitted `-w` as proof that `dumpLayout`
/// selected the focus window. `Focus window:` reports the numeric
/// window id, never the window name, so this matches the `WINDOW ID` column.
/// One reported id that matches exactly one discovered window is the only
/// case that counts as known; no focus line, several focus ids, an id that is
/// not listed and a duplicated id all fail explicitly rather than falling back
/// to another window.
pub(crate) fn focus(snapshot: &Snapshot) -> Result<&Window> {
    let mut ids = snapshot.focus_ids.iter();
    let Some(id) = ids.next() else {
        bail!("cannot determine the focus window: the device reported no focus window");
    };
    if ids.any(|other| other != id) {
        bail!(
            "cannot determine the focus window: the device reported several focus windows ({}); pass --window-id",
            snapshot.focus_ids.join(", ")
        );
    }
    let mut matching = snapshot.windows.iter().filter(|window| window.id == *id);
    let Some(window) = matching.next() else {
        bail!(
            "cannot determine the focus window: window id {id} is not in the device window table"
        );
    };
    if matching.next().is_some() {
        bail!("cannot determine the focus window: several windows share id {id}; pass --window-id");
    }
    Ok(window)
}

#[cfg(test)]
mod tests {
    use super::{COLUMNS, focus, parse};

    const RAW: &str = "ignored preface\nWindowName DisplayId Pid WinId Type\n\
                       ------------------------------------------------\n\
                       MainWindow 0 100 10 1\n\
                       Settings 0 101 11 1\n\
                       HiddenWindow 0 102 12 0\n\
                       Focus window: 10\n";

    #[test]
    fn rows_start_after_the_header_and_keep_the_declared_column_order() {
        let snapshot = parse(RAW);
        assert_eq!(snapshot.windows.len(), 3);
        assert_eq!(snapshot.rows(true).len(), 3);
        assert_eq!(
            snapshot.rows(false),
            [
                vec![
                    "10".to_owned(),
                    "MainWindow".to_owned(),
                    "0".to_owned(),
                    "100".to_owned(),
                    "1".to_owned()
                ],
                vec![
                    "11".to_owned(),
                    "Settings".to_owned(),
                    "0".to_owned(),
                    "101".to_owned(),
                    "1".to_owned()
                ]
            ]
        );
        // Every row carries one value per declared column, so the table and the
        // JSON record projection cannot drift apart.
        for row in snapshot.rows(true) {
            assert_eq!(row.len(), COLUMNS.len());
        }
    }

    #[test]
    fn rows_before_the_header_and_short_rows_are_ignored() {
        assert!(parse("MainWindow 0 100 10 1\n").windows.is_empty());
        assert!(
            parse("WindowName A B C D E\nonly three\nMainWindow 0 1 2 1\n")
                .windows
                .len()
                == 1
        );
        assert!(parse("").windows.is_empty());
    }

    #[test]
    fn focus_resolves_the_single_window_id_reported_by_the_device() {
        let snapshot = parse(RAW);
        let window = focus(&snapshot).unwrap();
        assert_eq!(window.id, "10");
        assert_eq!(window.name, "MainWindow");
        assert_eq!(window.number().unwrap(), 10);
    }

    #[test]
    fn focus_matches_the_numeric_id_not_a_window_named_like_it() {
        let snapshot = parse(
            "WindowName DisplayId Pid WinId Type\n\
             MainWindow 0 100 10 1\n\
             10 0 101 12 1\n\
             Focus window: 10\n",
        );
        let window = focus(&snapshot).unwrap();
        // The window literally named "10" has id 12; the focus value is the
        // id, so the MainWindow row with id 10 must win.
        assert_eq!(window.id, "10");
        assert_eq!(window.name, "MainWindow");
    }

    #[test]
    fn focus_is_unknown_when_missing_unlisted_duplicated_or_ambiguous() {
        let missing = focus(&parse("WindowName A B C D E\nMainWindow 0 100 10 1\n")).unwrap_err();
        assert!(missing.to_string().contains("no focus window"));

        let unlisted = focus(&parse(
            "WindowName A B C D E\nMainWindow 0 100 10 1\nFocus window: 99\n",
        ))
        .unwrap_err();
        assert!(
            unlisted
                .to_string()
                .contains("window id 99 is not in the device window table")
        );

        let duplicated = focus(&parse(
            "WindowName A B C D E\nMainWindow 0 100 10 1\nOther 0 101 10 1\n\
             Focus window: 10\n",
        ))
        .unwrap_err();
        assert!(
            duplicated
                .to_string()
                .contains("several windows share id 10")
        );

        let several = focus(&parse(
            "WindowName A B C D E\nMainWindow 0 100 10 1\nSettings 0 101 11 1\n\
             Focus window: 10\nFocus window: 11\n",
        ))
        .unwrap_err();
        assert!(several.to_string().contains("several focus windows"));
        assert!(several.to_string().contains("10, 11"));
    }

    #[test]
    fn repeated_identical_focus_lines_are_one_fact() {
        let snapshot = parse(
            "WindowName A B C D E\nMainWindow 0 100 10 1\n\
             Focus window: 10\nFocus window: 10\n",
        );
        assert_eq!(focus(&snapshot).unwrap().id, "10");
    }

    #[test]
    fn a_non_numeric_window_id_is_rejected_with_its_source_value() {
        let snapshot = parse("WindowName A B C D E\nMainWindow 0 100 Window42 1\n");
        let error = snapshot.windows[0].number().unwrap_err();
        assert!(error.to_string().contains("Window42"), "{error}");
    }
}
