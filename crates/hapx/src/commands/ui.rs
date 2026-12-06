//! `hapx ui`: the CLI adapter for the UI domain owner.
//!
//! Everything this file does is translation, discovery/plan/execution and
//! output projection:
//!
//! * clap arguments become the domain requests in [`crate::ui`] (screenshot
//!   request, layout scope/mode/element selection, input gesture, direction);
//! * the serial/toolchain discovery names the device boundary;
//! * [`crate::ui::layout`], [`crate::ui::screenshot`], [`crate::ui::window`]
//!   and [`crate::ui::input`] own the rules; [`crate::ui::device`] owns the
//!   injectable execution seams;
//! * the result is projected onto stdout/stderr, whose contract is unchanged:
//!   query results on stdout, status/progress on stderr, `--quiet` keeps
//!   results and drops status, `--json`/`--jq` keep the same document shape.
//!
//! Element and window selection is shared by the commands that take either
//! flag: `--element-id` / `--window-id` are the public names, and the
//! former `--id` / `--window` remain hidden aliases. A layout result is always
//! an element set; without an element id it contains each selected window's
//! root element.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result, bail};
use clap::{Args, Subcommand, ValueEnum};
use clap_complete::ArgValueCompleter;

use super::device::complete_devices;
use crate::{cli::JsonArgs, context::Context, device::selected_serial, output, process, ui};

pub fn handle(args: UiArgs, context: &Context) -> Result<()> {
    match args.command {
        UiCommand::Screenshot(args) => screenshot(args, context),
        UiCommand::Layout(args) => layout(args, context),
        UiCommand::Window(args) => match args.command {
            WindowCommand::List(args) => {
                windows(args.device.as_deref(), args.all, args.json, context)
            }
        },
        UiCommand::Click(args) => point("click", args, context),
        UiCommand::Doubleclick(args) => point("doubleClick", args, context),
        UiCommand::Longclick(args) => point("longClick", args, context),
        UiCommand::Swipe(args) => gesture("swipe", args, context),
        UiCommand::Fling(args) => gesture("fling", args, context),
        UiCommand::Drag(args) => gesture("drag", args, context),
        UiCommand::Dircfling(args) => {
            let hdc = context.toolchain()?.hdc();
            let serial = selected_serial(context, &hdc, args.device.as_deref())?;
            shell(
                context,
                &hdc,
                &serial,
                &[
                    "uitest",
                    "uiInput",
                    "dircFling",
                    ui::input::direction_argument(args.direction.into()),
                ],
            )
        }
        UiCommand::Text(args) => {
            let hdc = context.toolchain()?.hdc();
            let serial = selected_serial(context, &hdc, args.device.as_deref())?;
            if let (Some(x), Some(y)) = (args.x, args.y) {
                shell_owned(
                    context,
                    &hdc,
                    &serial,
                    &ui::input::text_at_args(x, y, args.text),
                )
            } else if let Some(element_id) = args.element_id {
                let (x, y) = resolve_node(context, &hdc, &serial, &element_id, args.window_id)?;
                shell_owned(
                    context,
                    &hdc,
                    &serial,
                    &ui::input::text_at_args(x, y, args.text),
                )
            } else {
                shell_owned(context, &hdc, &serial, &ui::input::text_args(args.text))
            }
        }
    }
}

fn point(action: &str, args: PointArgs, context: &Context) -> Result<()> {
    let hdc = context.toolchain()?.hdc();
    let serial = selected_serial(context, &hdc, args.device.as_deref())?;
    let (x, y) = match (args.x, args.y) {
        (Some(x), Some(y)) => (x, y),
        (None, None) => resolve_node(
            context,
            &hdc,
            &serial,
            args.element_id
                .as_deref()
                .context("provide either x and y coordinates or --element-id")?,
            args.window_id,
        )?,
        _ => bail!("x and y must be provided together"),
    };
    shell_owned(context, &hdc, &serial, &ui::input::point_args(action, x, y))
}

fn gesture(action: &str, args: GestureArgs, context: &Context) -> Result<()> {
    let hdc = context.toolchain()?.hdc();
    let serial = selected_serial(context, &hdc, args.device.as_deref())?;
    let gesture = ui::input::Gesture {
        x1: args.x1,
        y1: args.y1,
        x2: args.x2,
        y2: args.y2,
        speed: args.speed,
    };
    shell_owned(
        context,
        &hdc,
        &serial,
        &ui::input::gesture_args(action, &gesture),
    )
}

fn screenshot(args: ScreenshotArgs, context: &Context) -> Result<()> {
    let hdc = context.toolchain()?.hdc();
    let serial = selected_serial(context, &hdc, args.device.as_deref())?;
    let request = ui::screenshot::Request {
        path: args.path.as_deref(),
        stdout: args.stdout,
        display: args.display,
    };
    let plan = ui::screenshot::plan(
        &request,
        &hdc,
        &serial,
        std::process::id(),
        &std::env::temp_dir(),
        timestamp(),
    )?;
    output::status(context, output::Status::Capturing, "screenshot");
    let command_output =
        crate::device::capture_hdc_query(context, &plan.command, &process::SystemCommandExecutor);
    let bytes = if command_output
        .as_ref()
        .is_err_and(|error| ui::screenshot::needs_file_fallback(&error.to_string()))
        || command_output
            .as_ref()
            .is_ok_and(|output| ui::screenshot::needs_file_fallback(output))
    {
        ui::device::transfer(context, &plan.fallback, &process::SystemCommandExecutor)?
    } else {
        let output = command_output?;
        let (logs, payload) = ui::screenshot::split_output(&output)?;
        ui::device::report_tool_logs(context, logs);
        ui::screenshot::decode(payload)?
    };
    if !plan.format.matches(&bytes) {
        bail!("received screenshot is not a valid {}", plan.format.name());
    }
    if args.stdout {
        std::io::stdout().write_all(&bytes)?;
    } else {
        let destination = plan
            .destination
            .expect("file output must have a destination");
        fs::write(&destination, bytes)?;
        output::status(context, output::Status::Saved, destination.display());
    }
    Ok(())
}

fn layout(args: LayoutArgs, context: &Context) -> Result<()> {
    // Reject the conflicting scope before device discovery starts any external
    // command; clap already refuses it at parse time.
    let scope = ui::layout::WindowScope::new(args.window_id, args.all_windows)?;
    let structured =
        output::JsonOutput::new(LAYOUT_FIELDS, args.json.json, args.json.jq, "ui layout")?;
    let hdc = context.toolchain()?.hdc();
    let serial = selected_serial(context, &hdc, args.device.as_deref())?;
    let documents = layout_documents(context, &hdc, &serial, scope)?;
    let elements = ui::layout::select(
        &documents,
        args.mode.into(),
        args.depth,
        args.element_id.as_deref(),
    );
    output::result(format_layout(&elements, structured.as_ref())?);
    Ok(())
}

/// One raw dump per selected window: the explicit window, the discovered focus
/// window, or every discovered window in table order.
fn layout_documents(
    context: &Context,
    hdc: &Path,
    serial: &str,
    scope: ui::layout::WindowScope,
) -> Result<Vec<serde_json::Value>> {
    match scope {
        ui::layout::WindowScope::Window(window) => Ok(vec![ui::device::dump(
            context,
            hdc,
            serial,
            Some(window),
            &process::SystemCommandExecutor,
        )?]),
        ui::layout::WindowScope::Focus => {
            let snapshot =
                ui::device::windows(context, hdc, serial, &process::SystemCommandExecutor)?;
            let window = ui::window::focus(&snapshot)?.number()?;
            Ok(vec![ui::device::dump(
                context,
                hdc,
                serial,
                Some(window),
                &process::SystemCommandExecutor,
            )?])
        }
        ui::layout::WindowScope::All => {
            let snapshot =
                ui::device::windows(context, hdc, serial, &process::SystemCommandExecutor)?;
            snapshot
                .windows
                .iter()
                .map(|window| {
                    let window = window.number()?;
                    ui::device::dump(
                        context,
                        hdc,
                        serial,
                        Some(window),
                        &process::SystemCommandExecutor,
                    )
                })
                .collect()
        }
    }
}

fn resolve_node(
    context: &Context,
    hdc: &Path,
    serial: &str,
    element_id: &str,
    window_id: Option<u32>,
) -> Result<(i32, i32)> {
    // An element id without `--window-id` searches the focus window, the same
    // default `ui layout` uses; the omitted `-w` form is never treated as proof
    // that the device selected the focus window.
    let window = match window_id {
        Some(window) => window,
        None => {
            let snapshot =
                ui::device::windows(context, hdc, serial, &process::SystemCommandExecutor)?;
            ui::window::focus(&snapshot)?.number()?
        }
    };
    let value = ui::device::dump(
        context,
        hdc,
        serial,
        Some(window),
        &process::SystemCommandExecutor,
    )?;
    // Click reads the same raw-document id selection as layout and only adds
    // the uniqueness requirement; bounds decoding stays the layout owner's.
    ui::layout::resolve_center(&value, element_id)
}

const LAYOUT_FIELDS: &[output::Field] = &[
    output::field("id", "string", "Element id attribute"),
    output::field("type", "string", "Element type"),
    output::field("text", "string", "Original text"),
    output::field("bounds", "array", "Element bounds"),
    output::field("clickable", "boolean", "Clickable"),
    output::field("longClickable", "boolean", "Long-clickable"),
    output::field("scrollable", "boolean", "Scrollable"),
    output::field("checkable", "boolean", "Checkable"),
    output::field("hitTestBehavior", "string", "Normalized hit test behavior"),
    output::field("children", "array", "Child layout nodes"),
];

/// Project the element set onto the requested output.
///
/// `--json`/`--jq` always receive the complete top-level array; jq alone may
/// change the final shape. Text renders every selected subtree in turn and an
/// empty selection is a successful, explicit "no match" result.
fn format_layout(
    elements: &[ui::layout::LayoutNode],
    structured: Option<&output::JsonOutput>,
) -> Result<String> {
    match structured {
        Some(output) => output.format(&serde_json::to_value(elements)?),
        None if elements.is_empty() => Ok("No matching elements found.\n".to_owned()),
        None => Ok(format!("{}\n", ui::layout::render_all(elements))),
    }
}

fn windows(device: Option<&str>, all: bool, json: JsonArgs, context: &Context) -> Result<()> {
    let structured = output::JsonOutput::new(WINDOW_FIELDS, json.json, json.jq, "ui window list")?;
    let hdc = context.toolchain()?.hdc();
    let serial = selected_serial(context, &hdc, device)?;
    let snapshot = ui::device::windows(context, &hdc, &serial, &process::SystemCommandExecutor)?;
    output::result(format_window_rows(&snapshot.rows(all), structured)?);
    Ok(())
}

/// Column order shared by the human table and the `--json` record projection;
/// the first column is the id `--window-id` takes.
const WINDOW_HEADERS: [&str; 5] = ui::window::COLUMNS;

const WINDOW_FIELDS: &[output::Field] = &[
    output::field("windowId", "string", "Window id"),
    output::field("name", "string", "Window name"),
    output::field("displayId", "string", "Display id"),
    output::field("pid", "string", "Process id"),
    output::field("type", "string", "Window type"),
];

fn format_window_rows(
    rows: &[Vec<String>],
    structured: Option<output::JsonOutput>,
) -> Result<String> {
    let value = serde_json::Value::Array(output::record_values(&WINDOW_HEADERS, rows));
    match structured {
        Some(output) => output.format(&value),
        None if rows.is_empty() => Ok("No windows found.\n".to_owned()),
        None => Ok(format!("{}\n", output::table(&WINDOW_HEADERS, rows))),
    }
}

fn shell(context: &Context, hdc: &Path, serial: &str, args: &[&str]) -> Result<()> {
    shell_owned(
        context,
        hdc,
        serial,
        &args.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>(),
    )
}

fn shell_owned(context: &Context, hdc: &Path, serial: &str, args: &[String]) -> Result<()> {
    ui::device::inject(context, hdc, serial, args, &process::SystemCommandExecutor)
}

fn timestamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

impl From<LayoutMode> for ui::layout::Mode {
    fn from(mode: LayoutMode) -> Self {
        match mode {
            LayoutMode::Full => Self::Full,
            LayoutMode::Simplified => Self::Simplified,
        }
    }
}

impl From<Direction> for ui::input::Direction {
    fn from(direction: Direction) -> Self {
        match direction {
            Direction::Up => Self::Up,
            Direction::Down => Self::Down,
            Direction::Left => Self::Left,
            Direction::Right => Self::Right,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        Direction, LAYOUT_FIELDS, LayoutMode, WINDOW_FIELDS, format_layout, format_window_rows,
    };
    use crate::{output, ui};

    fn layout_document() -> serde_json::Value {
        json!({
            "attributes": { "type": "Root" },
            "children": [{
                "attributes": { "type": "Wrapper" },
                "children": [{
                    "attributes": { "id": "target", "type": "Button", "originalText": "Save" },
                    "children": [{ "attributes": { "id": "nested", "type": "Text" } }]
                }]
            }]
        })
    }

    #[test]
    fn layout_output_projection_renders_the_element_set_as_text_and_json() {
        let document = layout_document();
        let elements = ui::layout::select(
            std::slice::from_ref(&document),
            LayoutMode::Simplified.into(),
            0,
            Some("target"),
        );

        let table = format_layout(&elements, None).unwrap();
        assert_eq!(table, "Button#target [] \"Save\"\n  Text#nested []\n");

        let json = output::JsonOutput::new(LAYOUT_FIELDS, true, None, "ui layout")
            .unwrap()
            .expect("--json requests structured output");
        let rendered = format_layout(&elements, Some(&json)).unwrap();
        let rendered: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert!(rendered.is_array());
        assert_eq!(rendered[0]["id"], "target");
        assert_eq!(rendered[0]["text"], "Save");
        assert_eq!(rendered[0]["children"][0]["id"], "nested");
    }

    #[test]
    fn layout_text_projection_joins_several_elements_and_explains_an_empty_set() {
        let first = ui::layout::summarize(
            &json!({ "attributes": { "id": "a", "type": "Text" } }),
            0,
            0,
        );
        let second = ui::layout::summarize(
            &json!({ "attributes": { "id": "b", "type": "Text" } }),
            0,
            0,
        );

        assert_eq!(
            format_layout(&[first, second], None).unwrap(),
            "Text#a []\nText#b []\n"
        );
        assert_eq!(
            format_layout(&[], None).unwrap(),
            "No matching elements found.\n"
        );

        let json = output::JsonOutput::new(LAYOUT_FIELDS, true, None, "ui layout")
            .unwrap()
            .expect("--json requests structured output");
        assert_eq!(format_layout(&[], Some(&json)).unwrap(), "[]\n");
    }

    #[test]
    fn window_output_projection_keeps_table_json_and_empty_contracts() {
        let raw = "ignored preface\nWindowName DisplayId Pid WinId Type\n\
                   ------------------------------------------------\n\
                   MainWindow 0 100 10 1\n\
                   HiddenWindow 0 101 11 0\n\
                   Focus window: 10\n";
        let snapshot = ui::window::parse(raw);
        let rows = snapshot.rows(false);

        let table = format_window_rows(&rows, None).unwrap();
        let header = table.lines().next().unwrap();
        // The WINDOW ID is the first column so it can be copied into
        // --window-id without counting columns.
        assert!(header.trim_start().starts_with("WINDOW ID"), "{header}");
        assert_eq!(
            header.split_whitespace().collect::<Vec<_>>(),
            ["WINDOW", "ID", "NAME", "DISPLAY", "ID", "PID", "TYPE"]
        );
        assert_eq!(table.lines().count(), 2);
        assert_eq!(
            table
                .lines()
                .nth(1)
                .unwrap()
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["10", "MainWindow", "0", "100", "1"]
        );
        assert!(table.ends_with('\n'));

        assert_eq!(
            format_window_rows(&[], None).unwrap(),
            "No windows found.\n"
        );

        let json = output::JsonOutput::new(WINDOW_FIELDS, true, None, "ui window list")
            .unwrap()
            .expect("--json requests structured output");
        let rendered = format_window_rows(&snapshot.rows(true), Some(json)).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed[0]["windowId"], "10");
        assert_eq!(parsed[0]["name"], "MainWindow");
        assert_eq!(parsed[0]["displayId"], "0");
        assert_eq!(parsed[0]["pid"], "100");
        assert_eq!(parsed[0]["type"], "1");
        assert_eq!(parsed[1]["windowId"], "11");
    }

    #[test]
    fn cli_enums_translate_to_the_domain_vocabulary() {
        assert_eq!(
            ui::layout::Mode::from(LayoutMode::Full),
            ui::layout::Mode::Full
        );
        assert_eq!(
            ui::layout::Mode::from(LayoutMode::Simplified),
            ui::layout::Mode::Simplified
        );
        assert_eq!(ui::input::direction_argument(Direction::Up.into()), "0");
        assert_eq!(ui::input::direction_argument(Direction::Down.into()), "1");
        assert_eq!(ui::input::direction_argument(Direction::Left.into()), "2");
        assert_eq!(ui::input::direction_argument(Direction::Right.into()), "3");
    }
}

#[derive(Args, Debug)]
pub struct UiArgs {
    #[command(subcommand)]
    pub command: UiCommand,
}
#[derive(Subcommand, Debug)]
pub enum UiCommand {
    Screenshot(ScreenshotArgs),
    /// Dump the layout elements of the focus window, one window or all windows
    Layout(LayoutArgs),
    Window(WindowArgs),
    Click(PointArgs),
    Doubleclick(PointArgs),
    Longclick(PointArgs),
    Swipe(GestureArgs),
    Fling(GestureArgs),
    Drag(GestureArgs),
    Dircfling(DirectionArgs),
    Text(TextArgs),
}
#[derive(Args, Debug)]
pub struct ScreenshotArgs {
    /// Output file (.png/.jpg/.jpeg); defaults to screenshot-<timestamp>.png
    #[arg(long, value_name = "FILE", value_hint = clap::ValueHint::AnyPath)]
    pub path: Option<PathBuf>,
    /// Write raw PNG data to stdout instead of a file
    #[arg(long)]
    pub stdout: bool,
    #[arg(long)]
    pub display: Option<u32>,
    /// Target device name or serial
    #[arg(long, add = ArgValueCompleter::new(complete_devices))]
    pub device: Option<String>,
}
#[derive(Args, Debug)]
pub struct LayoutArgs {
    /// Target device name or serial
    #[arg(long, add = ArgValueCompleter::new(complete_devices))]
    pub device: Option<String>,
    #[arg(
        long,
        alias = "id",
        value_name = "ID",
        help = "Select the elements whose id attribute is exactly ID; every match and its subtree is returned",
        long_help = "Select the elements whose `id` attribute is exactly ID within the selected window(s). Every match is returned in window and document order: ancestors and descendants that share the id both remain, and distinct elements are never deduplicated. Matching runs on the complete layout before `--mode` and `--depth` are applied, so a deep element is still found. `--id` is accepted as a hidden compatibility alias."
    )]
    pub element_id: Option<String>,
    #[arg(
        long,
        alias = "window",
        value_name = "ID",
        help = "Dump this numeric window id instead of the focus window (see `hapx ui window list`)",
        long_help = "Dump the window with this numeric id, as listed in the WINDOW ID column of `hapx ui window list`. Without a window flag the command dumps the device's current focus window, discovered explicitly; when the focus window cannot be determined the command fails instead of falling back to another window. `--window` is accepted as a hidden compatibility alias."
    )]
    pub window_id: Option<u32>,
    #[arg(
        long,
        conflicts_with = "window_id",
        help = "Dump every window; cannot be combined with `--window-id`",
        long_help = "Dump every window the device lists, in window-table order, including windows the default `hapx ui window list` filter hides. Cannot be combined with `--window-id`; the combination is refused before any external command runs."
    )]
    pub all_windows: bool,
    #[arg(
        long,
        default_value_t = 0,
        value_name = "N",
        help = "Subtree depth per selected element; 0 means unlimited",
        long_help = "Maximum depth of each selected element's subtree. The selected element is the depth-0 root, so `--depth 1` keeps only that element; `0` means unlimited. Applied after element matching."
    )]
    pub depth: usize,
    #[command(flatten)]
    pub json: JsonArgs,
    #[arg(
        long,
        value_enum,
        default_value_t = LayoutMode::Simplified,
        help = "Keep the dumped tree or drop nodes without id, text or interaction",
        long_help = "`full` keeps the dumped tree. `simplified` drops nodes that carry no id, text or interaction; a selected element is always kept. Applied to each selected subtree after matching."
    )]
    pub mode: LayoutMode,
}
#[derive(Args, Debug)]
pub struct WindowArgs {
    #[command(subcommand)]
    pub command: WindowCommand,
}
#[derive(Subcommand, Debug)]
pub enum WindowCommand {
    /// List device windows
    List(WindowListArgs),
}
#[derive(Args, Debug)]
pub struct WindowListArgs {
    /// Target device name or serial
    #[arg(long, add = ArgValueCompleter::new(complete_devices))]
    pub device: Option<String>,
    /// Include windows the default listing hides
    #[arg(long)]
    pub all: bool,
    #[command(flatten)]
    pub json: JsonArgs,
}
#[derive(Args, Debug, Clone)]
pub struct PointArgs {
    pub x: Option<i32>,
    pub y: Option<i32>,
    /// Target device name or serial
    #[arg(long, add = ArgValueCompleter::new(complete_devices))]
    pub device: Option<String>,
    #[arg(
        long,
        alias = "id",
        value_name = "ID",
        help = "Click the element whose id attribute is exactly ID",
        long_help = "Click the center of the element whose `id` attribute is exactly ID. The element must be unique in the selected window; several matches fail instead of choosing one. `--id` is accepted as a hidden compatibility alias."
    )]
    pub element_id: Option<String>,
    #[arg(
        long,
        alias = "window",
        value_name = "ID",
        help = "Search this numeric window id instead of the focus window",
        long_help = "Search the window with this numeric id, as listed in the WINDOW ID column of `hapx ui window list`. Without it the focus window is discovered explicitly; when it cannot be determined the command fails. `--window` is accepted as a hidden compatibility alias."
    )]
    pub window_id: Option<u32>,
}
#[derive(Args, Debug)]
pub struct GestureArgs {
    pub x1: i32,
    pub y1: i32,
    pub x2: i32,
    pub y2: i32,
    /// Target device name or serial
    #[arg(long, add = ArgValueCompleter::new(complete_devices))]
    pub device: Option<String>,
    #[arg(long)]
    pub speed: Option<u32>,
}
#[derive(Args, Debug)]
pub struct DirectionArgs {
    #[arg(value_enum)]
    pub direction: Direction,
    /// Target device name or serial
    #[arg(long, add = ArgValueCompleter::new(complete_devices))]
    pub device: Option<String>,
}
#[derive(Args, Debug)]
pub struct TextArgs {
    pub text: String,
    pub x: Option<i32>,
    pub y: Option<i32>,
    /// Target device name or serial
    #[arg(long, add = ArgValueCompleter::new(complete_devices))]
    pub device: Option<String>,
    #[arg(
        long,
        alias = "id",
        value_name = "ID",
        help = "Type at the element whose id attribute is exactly ID",
        long_help = "Type at the center of the element whose `id` attribute is exactly ID. The element must be unique in the selected window; several matches fail instead of choosing one. `--id` is accepted as a hidden compatibility alias."
    )]
    pub element_id: Option<String>,
    #[arg(
        long,
        alias = "window",
        value_name = "ID",
        help = "Search this numeric window id instead of the focus window",
        long_help = "Search the window with this numeric id, as listed in the WINDOW ID column of `hapx ui window list`. Without it the focus window is discovered explicitly; when it cannot be determined the command fails. `--window` is accepted as a hidden compatibility alias."
    )]
    pub window_id: Option<u32>,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutMode {
    Full,
    Simplified,
}
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Up,
    Down,
    Left,
    Right,
}
