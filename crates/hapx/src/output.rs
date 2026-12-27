use std::{
    fmt::{self, Display},
    io::{self, IsTerminal as _, Write as _},
    time::Duration,
};

use anstyle::{AnsiColor, Color, Style};
use anyhow::{Result, anyhow, bail};
use comfy_table::{Cell, Table, presets::NOTHING};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use jaq_core::load::{Arena, File, Loader};
use jaq_core::{Compiler, Ctx, Vars, data, unwrap_valr};
use jaq_json::Val;

use crate::context::Context;

/// Process exit codes: the stable contract every hapx command exits through.
///
/// | Code | Meaning |
/// | ---- | ------- |
/// | `EXIT_SUCCESS` | the command completed cleanly |
/// | `EXIT_ERROR` | the command completed but found a problem (diagnostics, runtime failure) |
/// | `EXIT_USAGE` | usage or discovery error: bad arguments, missing project, unresolvable toolchain |
/// | `EXIT_INTERNAL` | reserved: an internal failure, a cancelled run, or an incomplete result |
///
/// The `check` command owns its own four-code space (`0`/`1`/`2`/`3`) and
/// exits through `std::process::exit` directly; every other command goes
/// through `main_entry`, which maps `UsageError` to `EXIT_USAGE` and every
/// other error to `EXIT_ERROR`.
#[expect(dead_code)]
pub const EXIT_SUCCESS: i32 = 0;
pub const EXIT_ERROR: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
#[expect(dead_code)]
pub const EXIT_INTERNAL: i32 = 3;

/// A usage or discovery error: the command cannot run because the input, the
/// project, or the environment is wrong.
///
/// `main_entry` maps this to [`EXIT_USAGE`] so an agent can tell a bad
/// invocation apart from a runtime failure without parsing stderr.
#[derive(Debug)]
pub struct UsageError(pub String);

impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UsageError {}

const STATUS_STYLE: Style = Style::new()
    .fg_color(Some(Color::Ansi(AnsiColor::Green)))
    .bold();
const WARNING_STYLE: Style = Style::new()
    .fg_color(Some(Color::Ansi(AnsiColor::Yellow)))
    .bold();
const ERROR_STYLE: Style = Style::new()
    .fg_color(Some(Color::Ansi(AnsiColor::Red)))
    .bold();
const COMMAND_STYLE: Style = Style::new().fg_color(Some(Color::Ansi(AnsiColor::Cyan)));
const DETAIL_STYLE: Style = Style::new().dimmed();
const SPINNER_TEMPLATE: &str = "{prefix}{spinner} {msg}";
/// A phase line carries no status label: `<spinner> <message>`.
/// The label column is for statuses such as `Checking`; a phase is the whole
/// message, so adding a second label would shift every later line.
const PHASE_TEMPLATE: &str = "{spinner} {msg}";
/// The coloured bars carry their fill colours inside the template literal,
/// because `indicatif` renders that literal itself and never consults
/// anstream: the escapes cannot be stripped at write time the way every other
/// hapx status line strips them.
const BAR_TEMPLATE: &str = "{prefix}{spinner} {msg} [{bar:24.cyan/blue}] {pos}/{len}";
const BYTES_BAR_TEMPLATE: &str =
    "{prefix}{spinner} {msg} [{bar:24.cyan/blue}] {percent}% ({bytes}/{total_bytes})";
/// The same two bars without the colour spec, selected when hapx is not
/// colouring. Only the colour spec may differ between a pair: the placeholder
/// sets are asserted equal below, so switching colour off can never drop
/// `{percent}`, `{bytes}` or `{total_bytes}`. The filled and unfilled halves
/// stay distinguishable through the `=>-` progress characters, not colour.
const PLAIN_BAR_TEMPLATE: &str = "{prefix}{spinner} {msg} [{bar:24}] {pos}/{len}";
const PLAIN_BYTES_BAR_TEMPLATE: &str =
    "{prefix}{spinner} {msg} [{bar:24}] {percent}% ({bytes}/{total_bytes})";
const PROGRESS_STATUS_WIDTH: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Building,
    Capturing,
    Checking,
    Created,
    Finished,
    Installed,
    Linked,
    Removed,
    Renamed,
    Saved,
    Selected,
    Started,
    Stopped,
    Synced,
    Syncing,
    Updated,
    Waiting,
}

impl Display for Status {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Building => "Building",
            Self::Capturing => "Capturing",
            Self::Checking => "Checking",
            Self::Created => "Created",
            Self::Finished => "Finished",
            Self::Installed => "Installed",
            Self::Linked => "Linked",
            Self::Removed => "Removed",
            Self::Renamed => "Renamed",
            Self::Saved => "Saved",
            Self::Selected => "Selected",
            Self::Started => "Started",
            Self::Stopped => "Stopped",
            Self::Synced => "Synced",
            Self::Syncing => "Syncing",
            Self::Updated => "Updated",
            Self::Waiting => "Waiting",
        };
        formatter.pad(label)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgressStatus {
    Checking,
    Fetching,
    Indexing,
    Starting,
    Waiting,
}

impl Display for ProgressStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Checking => "Checking",
            Self::Fetching => "Fetching",
            Self::Indexing => "Indexing",
            Self::Starting => "Starting",
            Self::Waiting => "Waiting",
        };
        formatter.pad(label)
    }
}

pub fn status(context: &Context, status: Status, message: impl Display) {
    status_unless_quiet(context.quiet, status, message);
}

pub(crate) fn status_unless_quiet(quiet: bool, status: Status, message: impl Display) {
    if !quiet {
        write_status(status, message);
    }
}

pub fn warning(context: &Context, message: impl Display) {
    if !context.quiet {
        anstream::eprintln!(
            "{WARNING_STYLE}{:>10}{WARNING_STYLE:#} {message}",
            "Warning"
        );
    }
}

pub fn error(message: impl Display) {
    anstream::eprintln!("{ERROR_STYLE}{:>10}{ERROR_STYLE:#} {message}", "Error");
}

pub fn command(context: &Context, command: impl Display) {
    if context.verbose {
        anstream::eprintln!(
            "{COMMAND_STYLE}{:>10}{COMMAND_STYLE:#} {command}",
            "Running"
        );
    }
}

pub fn detail(context: &Context, message: impl Display) {
    if context.verbose {
        anstream::eprintln!("{DETAIL_STYLE}{:>10}{DETAIL_STYLE:#} {message}", "Detail");
    }
}

pub fn result(value: impl Display) {
    anstream::print!("{value}");
}

/// Write one already-styled chunk to stdout and flush it, reporting the write
/// error.
///
/// [`result`] goes through `anstream::print!`, which deliberately swallows a
/// broken pipe. The check's streaming diagnostics need the error instead: a
/// failed write means the block was not delivered, so it must stay eligible for
/// the final rendering. Colour is already resolved by the caller, so the same
/// anstream decision still strips or keeps ANSI for the actual stdout stream.
pub(crate) fn write_stdout(text: &str) -> io::Result<()> {
    let mut stream = anstream::stdout();
    stream.write_all(text.as_bytes())?;
    stream.flush()
}

pub fn result_line(value: impl Display) {
    anstream::println!("{value}");
}

pub fn stderr(value: impl Display) {
    anstream::eprint!("{value}");
}

pub fn stderr_line(value: impl Display) {
    anstream::eprintln!("{value}");
}

fn prompt(message: impl Display) -> io::Result<()> {
    anstream::eprint!("{message}");
    io::stderr().flush()
}

pub fn confirm(message: impl Display, noninteractive_error: impl Display) -> Result<bool> {
    if !io::stdin().is_terminal() {
        bail!(noninteractive_error.to_string());
    }
    prompt(message)?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

#[must_use = "progress must be finished or cleared"]
pub struct Progress {
    bar: ProgressBar,
    quiet: bool,
}

impl Progress {
    pub fn spinner(context: &Context, status: ProgressStatus, message: impl Display) -> Self {
        let target = if context.quiet || !io::stderr().is_terminal() {
            ProgressDrawTarget::hidden()
        } else {
            ProgressDrawTarget::stderr_with_hz(12)
        };
        let progress = Self::with_draw_target(target, context.quiet, status, message);
        progress.bar.enable_steady_tick(Duration::from_millis(100));
        progress
    }

    /// Build one progress line over an explicit draw target.
    ///
    /// The steady tick is left out on purpose so tests can render a single
    /// static frame into a buffered target and assert what a user actually
    /// sees, rather than only the style inputs.
    fn with_draw_target(
        target: ProgressDrawTarget,
        quiet: bool,
        status: ProgressStatus,
        message: impl Display,
    ) -> Self {
        let bar = ProgressBar::with_draw_target(None, target);
        bar.set_style(spinner_style());
        let (prefix, message) = progress_parts(status, message);
        bar.set_prefix(prefix);
        bar.set_message(message);
        Self { bar, quiet }
    }

    pub fn set_status(&self, status: ProgressStatus, message: impl Display) {
        let (prefix, message) = progress_parts(status, message);
        self.bar.set_prefix(prefix);
        self.bar.set_message(message);
    }

    pub fn set_progress(
        &self,
        status: ProgressStatus,
        message: impl Display,
        position: u64,
        length: u64,
    ) {
        self.apply_progress_bar(bar_style(), status, message, position, length);
    }

    /// Show a byte-transfer progress bar with a human-readable size and percent.
    pub fn set_bytes_progress(
        &self,
        status: ProgressStatus,
        message: impl Display,
        position: u64,
        length: u64,
    ) {
        self.apply_progress_bar(bytes_bar_style(), status, message, position, length);
    }

    fn apply_progress_bar(
        &self,
        style: ProgressStyle,
        status: ProgressStatus,
        message: impl Display,
        position: u64,
        length: u64,
    ) {
        let (prefix, message) = progress_parts(status, message);
        self.bar.set_style(style);
        self.bar.set_prefix(prefix);
        self.bar.set_message(message);
        self.bar.set_length(length);
        self.bar.set_position(position);
    }

    pub fn set_spinner(&self, status: ProgressStatus, message: impl Display) {
        let (prefix, message) = progress_parts(status, message);
        self.bar.set_style(spinner_style());
        self.bar.set_prefix(prefix);
        self.bar.set_message(message);
        self.bar.set_length(0);
        self.bar.enable_steady_tick(Duration::from_millis(100));
    }

    /// A phase spinner with no status label: `<spinner> <message>`.
    ///
    /// `hapx check` uses this for the lifecycle phases (`Loading project`,
    /// `Planning checks (729 targets)`, ...) that are not one of the shared
    /// statuses. Hidden on a non-TTY or under `--quiet`, exactly like
    /// [`spinner`](Self::spinner).
    pub fn phase(quiet: bool, message: impl Display) -> Self {
        let target = if quiet || !io::stderr().is_terminal() {
            ProgressDrawTarget::hidden()
        } else {
            ProgressDrawTarget::stderr_with_hz(12)
        };
        let bar = ProgressBar::with_draw_target(None, target);
        bar.set_style(phase_style());
        bar.set_message(message.to_string());
        bar.enable_steady_tick(Duration::from_millis(100));
        Self { bar, quiet }
    }

    /// [`phase`](Self::phase) over an explicit draw target, for tests that
    /// assert the rendered frame instead of the hidden production one.
    #[cfg(test)]
    fn phase_with_draw_target(target: ProgressDrawTarget, message: impl Display) -> Self {
        let bar = ProgressBar::with_draw_target(None, target);
        bar.set_style(phase_style());
        bar.set_message(message.to_string());
        Self { bar, quiet: true }
    }

    /// Replace a phase line's message, keeping the spinner alive.
    pub fn set_phase(&self, message: impl Display) {
        self.bar.set_style(phase_style());
        self.bar.set_prefix("");
        self.bar.set_message(message.to_string());
        self.bar.set_length(0);
        self.bar.enable_steady_tick(Duration::from_millis(100));
    }

    pub fn suspend<T>(&self, operation: impl FnOnce() -> T) -> T {
        self.bar.suspend(operation)
    }

    pub fn finish(self, status: Status, message: impl Display) {
        self.bar.finish_and_clear();
        if !self.quiet {
            write_status(status, message);
        }
    }

    pub fn clear(self) {
        self.bar.finish_and_clear();
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        self.bar.finish_and_clear();
    }
}

fn write_status(status: Status, message: impl Display) {
    anstream::eprintln!("{STATUS_STYLE}{status:>10}{STATUS_STYLE:#} {message}");
}

/// The leading padding and the status-plus-message column of a live progress
/// line.
///
/// The status label is rendered with the same [`STATUS_STYLE`] as every other
/// hapx status line, so a running command starts like a finished one. The
/// padding is derived from the unstyled label, so the ANSI wrapper can never
/// move the shared message column.
fn progress_parts(status: ProgressStatus, message: impl Display) -> (String, String) {
    progress_parts_with_color(status, message, progress_colors())
}

fn progress_parts_with_color(
    status: ProgressStatus,
    message: impl Display,
    color: bool,
) -> (String, String) {
    let label = status.to_string();
    let padding = PROGRESS_STATUS_WIDTH
        .checked_sub(label.chars().count())
        .expect("progress status must fit beside the spinner");
    let label = if color {
        format!("{STATUS_STYLE}{label}{STATUS_STYLE:#}")
    } else {
        label
    };
    (" ".repeat(padding), format!("{label} {message}"))
}

/// Whether live progress may emit ANSI escapes.
///
/// indicatif writes straight to stderr and never consults anstream, so the
/// decision has to be taken here. It must be *anstream's* decision rather than
/// a bare `isatty` check: `NO_COLOR`, `CLICOLOR`, `CLICOLOR_FORCE`, `CI` and
/// `TERM=dumb` all change whether every other hapx status line is coloured
/// (`write_status` goes through `anstream::eprintln!`), and a live progress
/// label that ignored them would contradict the rest of the same output.
fn progress_colors() -> bool {
    color_enabled(anstream::AutoStream::choice(&io::stderr()))
}

/// Whether hapx is colouring **stdout**.
///
/// This is the same anstream decision [`result`] writes through, resolved for
/// the actual stdout stream and the process-global `--color` choice. The rich
/// `hapx check` renderer takes the answer as data and never probes a terminal
/// itself; stderr progress keeps its own independent decision
/// ([`progress_colors`]).
pub fn stdout_colors() -> bool {
    color_enabled(anstream::AutoStream::choice(&io::stdout()))
}

/// Whether hapx is colouring **stderr**.
///
/// The same decision [`progress_colors`] makes, exposed for the check's
/// diagnostic preview, which writes to stderr and must agree with the live
/// progress line beside it.
pub(crate) fn stderr_colors() -> bool {
    progress_colors()
}

/// An unconditional `Detail` line.
///
/// [`detail`] gates on `--verbose`; a caller that resolved the verbose
/// decision itself (the check progress observer) prints through this so the
/// line keeps the shared `Detail` column and styling.
pub(crate) fn detail_line(message: impl Display) {
    anstream::eprintln!("{DETAIL_STYLE}{:>10}{DETAIL_STYLE:#} {message}", "Detail");
}

/// The colour decision itself, split out so it can be asserted without
/// touching process-wide environment or the global colour choice.
fn color_enabled(choice: anstream::ColorChoice) -> bool {
    match choice {
        anstream::ColorChoice::Always | anstream::ColorChoice::AlwaysAnsi => true,
        anstream::ColorChoice::Never | anstream::ColorChoice::Auto => false,
    }
}

fn spinner_style() -> ProgressStyle {
    // The spinner template holds no colour spec, so it needs no variant.
    ProgressStyle::default_spinner()
        .template(SPINNER_TEMPLATE)
        .expect("the built-in spinner template must be valid")
}

fn phase_style() -> ProgressStyle {
    // The phase template also holds no colour spec: the whole line is the
    // message, and there is no status label to style.
    ProgressStyle::default_spinner()
        .template(PHASE_TEMPLATE)
        .expect("the built-in phase template must be valid")
}

/// The bar template to render with, given whether hapx is colouring.
///
/// The decision is a pure choice so it can be asserted without a terminal:
/// `indicatif` paints template colours through `console::Style`, whose own
/// detection sees `NO_COLOR`, `TERM` and the tty but cannot see hapx's
/// `--color`, so the plain template is the only way `--color never` can be
/// honoured on a terminal that `console` still considers colourful.
fn bar_template(color: bool) -> &'static str {
    if color {
        BAR_TEMPLATE
    } else {
        PLAIN_BAR_TEMPLATE
    }
}

fn bytes_bar_template(color: bool) -> &'static str {
    if color {
        BYTES_BAR_TEMPLATE
    } else {
        PLAIN_BYTES_BAR_TEMPLATE
    }
}

fn bar_style() -> ProgressStyle {
    progress_bar_style(bar_template(progress_colors()))
}

fn bytes_bar_style() -> ProgressStyle {
    progress_bar_style(bytes_bar_template(progress_colors()))
}

fn progress_bar_style(template: &'static str) -> ProgressStyle {
    ProgressStyle::default_bar()
        .template(template)
        .expect("the built-in progress template must be valid")
        .progress_chars("=>-")
}

/// Device, window and emulator inventories use borderless aligned columns.
pub fn table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut table = Table::new();
    table.load_preset(NOTHING).set_header(headers);
    for row in rows {
        table.add_row(row.iter().map(Cell::new));
    }
    table.to_string()
}

/// Human-readable records: a heading followed by left-aligned lowercase fields.
/// Records are separated by a blank line. Long values are never truncated;
/// continuation lines are indented so they cannot masquerade as another field.
pub fn records(headers: &[&str], rows: &[Vec<String>]) -> String {
    rows.iter()
        .map(|row| {
            let Some((name, values)) = row.split_first() else {
                return String::new();
            };
            record(
                name,
                headers
                    .iter()
                    .skip(1)
                    .zip(values)
                    .map(|(key, value)| (*key, value.as_str())),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn record<'a>(name: &str, fields: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    let mut text = format!("{}\n", continuation(name));
    for (key, value) in fields {
        text.push_str(&format!(
            "{}: {}\n",
            key.to_lowercase().replace(' ', "-"),
            continuation(value)
        ));
    }
    text
}

/// A compact list entry, with secondary information kept on the same line.
pub fn list_entry(name: &str, description: &str) -> String {
    format!("{} ({})\n", continuation(name), continuation(description))
}

/// The human-readable notice that a `--limit` cap withheld records, e.g.
/// `3 more results not shown (--limit)`.
///
/// `shown` is how many records were printed and `matched` how many the command
/// could prove exist; `noun` is the singular name of one record (pluralised
/// here so both commands word the notice identically). `lower_bound` says
/// `matched` is a floor rather than a total — a bounded over-fetch may have
/// withheld matches it never counted — and then the notice says
/// `at least N more` instead of claiming an exact figure.
///
/// Structured output (`--json` / `--jq`) never calls this: the notice belongs
/// to the human-read channel only. Returns `None` when nothing was withheld,
/// so a complete list never grows a noise line. A zero cap is not special: it
/// shows nothing, so all matches are reported as hidden.
pub(crate) fn limit_notice(
    shown: usize,
    matched: usize,
    noun: &str,
    lower_bound: bool,
) -> Option<String> {
    if matched <= shown {
        return None;
    }
    let hidden = matched - shown;
    let plural = if hidden == 1 { "" } else { "s" };
    let bound = if lower_bound { "at least " } else { "" };
    // With nothing printed, "more" would claim an earlier row that is not there.
    let more = if shown == 0 { "" } else { "more " };
    Some(format!(
        "{bound}{hidden} {more}{noun}{plural} not shown (--limit)\n"
    ))
}

fn continuation(value: &str) -> String {
    value.replace('\n', "\n  ")
}

pub(crate) fn record_values(headers: &[&str], rows: &[Vec<String>]) -> Vec<serde_json::Value> {
    rows.iter()
        .map(|row| {
            headers
                .iter()
                .zip(row)
                .map(|(key, value)| (camel_case(key), serde_json::Value::String(value.clone())))
                .collect::<serde_json::Map<_, _>>()
                .into()
        })
        .collect()
}

/// A statically declared JSON output field for one command family.
#[derive(Clone, Copy, Debug)]
pub struct Field {
    pub name: &'static str,
    pub ty: &'static str,
    pub description: &'static str,
}

/// Declare one [`Field`]; designed for use in `const` arrays.
pub const fn field(name: &'static str, ty: &'static str, description: &'static str) -> Field {
    Field {
        name,
        ty,
        description,
    }
}

/// Pre-validated `--json` / `--jq` output options. `None` (the result of
/// [`JsonOutput::new`] without either flag) means the default human-readable
/// output. The CLI validates jq before dispatch, and construction keeps the
/// same guarantee for internal callers.
pub struct JsonOutput {
    filter: Option<JqFilter>,
}

impl std::fmt::Debug for JsonOutput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JsonOutput")
            .field(
                "jq",
                &self.filter.as_ref().map(|filter| filter.source.as_str()),
            )
            .finish()
    }
}

struct JqFilter {
    source: String,
    compiled: jaq_core::Filter<data::JustLut<Val>>,
    fields: Vec<Field>,
    usage: String,
}

impl JsonOutput {
    /// Interpret `--json` / `--jq` and compile jq before the caller runs any
    /// business logic.
    pub fn new(
        declared: &[Field],
        json: bool,
        jq: Option<String>,
        usage: &str,
    ) -> Result<Option<Self>> {
        let filter = match jq.as_ref() {
            Some(expression) if expression.trim().is_empty() => {
                bail!("--jq expression must not be empty")
            }
            Some(expression) => Some(compile_jq(expression, declared, usage)?),
            None => None,
        };
        if !json && jq.is_none() {
            Ok(None)
        } else {
            Ok(Some(Self { filter }))
        }
    }

    /// Render the complete structured result with either the jq filter or a
    /// pretty-printed JSON document. Everything is formatted into a
    /// buffer first so later evaluation failures never leave partial output.
    pub fn format(&self, value: &serde_json::Value) -> Result<String> {
        match &self.filter {
            Some(filter) => filter.evaluate(value),
            None => Ok(format!("{}\n", serde_json::to_string_pretty(value)?)),
        }
    }
}

impl JqFilter {
    fn evaluate(&self, input: &serde_json::Value) -> Result<String> {
        let input = serde_json::from_value::<Val>(input.clone())?;
        let context = Ctx::<data::JustLut<Val>>::new(&self.compiled.lut, Vars::new([]));
        let results = self.compiled.id.run((context, input)).map(unwrap_valr);
        let mut buffer = String::new();
        for result in results {
            let value = result.map_err(|error| {
                let error = truncate(&error.to_string(), 500);
                anyhow!(
                    "--jq evaluation failed\n  expression: {}\n  {}\n{}",
                    self.source,
                    error,
                    field_hint(&self.fields, &self.usage),
                )
            })?;
            buffer.push_str(&format_jq_result(&value));
        }
        Ok(buffer)
    }
}

fn truncate(value: &str, limit: usize) -> String {
    let mut chars = value.chars();
    let prefix = chars.by_ref().take(limit).collect::<String>();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}
fn compile_jq(expression: &str, declared: &[Field], usage: &str) -> Result<JqFilter> {
    let program = File {
        code: expression,
        path: (),
    };
    let definitions = jaq_core::defs()
        .chain(jaq_std::defs())
        .chain(jaq_json::defs());
    let functions = jaq_core::funs()
        .chain(jaq_std::funs())
        .chain(jaq_json::funs());
    let loader = Loader::new(definitions);
    let arena = Arena::default();
    let modules = loader.load(&arena, program).map_err(|errors| {
        let details = errors
            .into_iter()
            .map(|(_, error)| format_load_error(expression, error))
            .collect::<Vec<_>>()
            .join("\n  ");
        anyhow!(
            "invalid --jq expression\n  expression: {expression}\n  {details}\n{}",
            field_hint_from_declarations(declared, usage)
        )
    })?;
    let compiled = Compiler::default()
        .with_funs(functions)
        .compile(modules)
        .map_err(|errors| {
            let details = errors
                .into_iter()
                .flat_map(|(_, errors)| errors)
                .map(|(name, kind)| format!("undefined {} `{name}`", kind.as_str()))
                .collect::<Vec<_>>()
                .join("\n  ");
            anyhow!(
                "invalid --jq expression\n  expression: {expression}\n  {details}\n{}",
                field_hint_from_declarations(declared, usage)
            )
        })?;
    Ok(JqFilter {
        source: expression.to_owned(),
        compiled,
        fields: declared.to_vec(),
        usage: usage.to_owned(),
    })
}

fn format_load_error(expression: &str, error: jaq_core::load::Error<&str>) -> String {
    match error {
        jaq_core::load::Error::Lex(errors) => errors
            .into_iter()
            .map(|(expected, found)| {
                format_error_location(expression, found, expected.as_str(), found)
            })
            .collect::<Vec<_>>()
            .join("; "),
        jaq_core::load::Error::Parse(errors) => errors
            .into_iter()
            .map(|(expected, found)| {
                let description = if found.is_empty() {
                    "end of expression"
                } else {
                    found
                };
                format_error_location(expression, found, expected.as_str(), description)
            })
            .collect::<Vec<_>>()
            .join("; "),
        jaq_core::load::Error::Io(errors) => errors
            .into_iter()
            .map(|(path, error)| format!("cannot load module `{path}`: {error}"))
            .collect::<Vec<_>>()
            .join("; "),
    }
}

fn format_error_location(expression: &str, fragment: &str, expected: &str, found: &str) -> String {
    let offset = if found == "end of expression" {
        expression.len()
    } else {
        fragment.as_ptr() as usize - expression.as_ptr() as usize
    };
    let prefix = &expression[..offset.min(expression.len())];
    let line = prefix.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let column = prefix
        .rsplit_once('\n')
        .map_or(prefix.chars().count(), |(_, rest)| rest.chars().count())
        + 1;
    format!("line {line}, column {column}: expected {expected}, found {found:?}")
}

pub(crate) fn validate_jq_expression(expression: &str) -> std::result::Result<String, String> {
    compile_jq(expression, &[], "<command>")
        .map(|_| expression.to_owned())
        .map_err(|error| error.to_string())
}

fn field_hint_from_declarations(declared: &[Field], usage: &str) -> String {
    field_hint(declared, usage)
}

fn field_hint(fields: &[Field], usage: &str) -> String {
    if fields.is_empty() {
        return "  the command was not run because the jq expression is invalid".to_owned();
    }
    let fields = fields
        .iter()
        .map(|field| format!("{} ({}: {})", field.name, field.ty, field.description))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "  available top-level fields: {}\n  run 'hapx {usage} --help' for details",
        fields
    )
}

/// Format one jq result like GitHub CLI: strings and scalars are printed raw,
/// top-level null is an empty line, and containers
/// are JSON-encoded. Each result is followed by a newline.
fn format_jq_result(value: &Val) -> String {
    match value {
        Val::TStr(text) => format!("{}\n", jaq_json::bstr(&**text)),
        Val::Null => "\n".to_owned(),
        other => format!("{other}\n"),
    }
}

fn camel_case(value: &str) -> String {
    let mut result = String::new();
    let mut upper = false;
    for c in value.chars() {
        if matches!(c, ' ' | '_' | '-') {
            upper = true;
        } else if upper {
            result.extend(c.to_uppercase());
            upper = false;
        } else {
            result.extend(c.to_lowercase());
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_vocabulary_is_short_and_stable() {
        assert_eq!(Status::Building.to_string(), "Building");
        assert_eq!(Status::Finished.to_string(), "Finished");
        assert_eq!(Status::Installed.to_string(), "Installed");
    }

    #[test]
    fn json_records_camel_case_headers_and_pair_only_available_cells() {
        let values = record_values(
            &["DEVICE NAME", "os-version", "EMPTY_COLUMN"],
            &[vec!["Phone".to_owned(), "6.0".to_owned()]],
        );
        assert_eq!(
            values,
            [serde_json::json!({ "deviceName": "Phone", "osVersion": "6.0" })]
        );
    }

    const SAMPLE_FIELDS: &[Field] = &[
        field("name", "string", "Sample name"),
        field("version", "number", "Sample version"),
        field("active", "boolean", "Whether active"),
    ];

    fn sample_records() -> serde_json::Value {
        serde_json::json!([
            {"name": "one", "version": 1, "active": true, "hidden": "x"},
            {"name": "two", "version": 2, "active": false, "hidden": "y"},
        ])
    }

    #[test]
    fn structured_output_is_selected_only_by_requested_flags() {
        assert!(
            JsonOutput::new(SAMPLE_FIELDS, false, None, "sample")
                .unwrap()
                .is_none()
        );
        assert!(
            JsonOutput::new(SAMPLE_FIELDS, true, None, "sample")
                .unwrap()
                .is_some()
        );
        assert!(
            JsonOutput::new(SAMPLE_FIELDS, false, Some(".name".into()), "sample")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn bare_json_keeps_the_full_structure_and_hidden_fields() {
        let output = JsonOutput::new(SAMPLE_FIELDS, true, None, "sample")
            .unwrap()
            .expect("bare --json requests structured output");
        let rendered = output.format(&sample_records()).unwrap();
        assert!(rendered.contains("\"hidden\": \"x\""));
    }

    #[test]
    fn jq_prints_scalars_raw_and_containers_as_json() {
        let output = JsonOutput::new(SAMPLE_FIELDS, false, Some("map(.)".into()), "sample")
            .unwrap()
            .expect("--jq requests structured output");

        let cases = [
            ("\"text\"", "text\n"),
            ("null", "\n"),
            ("true", "true\n"),
            ("42", "42\n"),
            ("1.5", "1.5\n"),
            ("1e21", "1e21\n"),
        ];
        for (expression, expected) in cases {
            let structured =
                JsonOutput::new(SAMPLE_FIELDS, false, Some(expression.into()), "sample")
                    .unwrap()
                    .expect("--jq requests structured output");
            assert_eq!(
                structured.format(&serde_json::Value::Null).unwrap(),
                expected,
                "expression {expression}"
            );
        }

        // Objects and arrays are JSON-encoded with a trailing newline; strings
        // inside a container keep their quotes.
        assert_eq!(
            output
                .format(&serde_json::json!(["a", 1, true, null]))
                .unwrap(),
            "[\"a\",1,true,null]\n"
        );
    }

    #[test]
    fn jq_streams_multiple_results_one_per_line_and_empty_is_silent() {
        let structured = JsonOutput::new(
            SAMPLE_FIELDS,
            false,
            Some("map(.name) | .[][1:]".into()),
            "sample",
        )
        .unwrap()
        .expect("--jq requests structured output");
        assert_eq!(structured.format(&sample_records()).unwrap(), "ne\nwo\n");

        let none = JsonOutput::new(SAMPLE_FIELDS, false, Some("select(false)".into()), "sample")
            .unwrap()
            .expect("--jq requests structured output");
        assert_eq!(none.format(&sample_records()).unwrap(), "");
    }

    #[test]
    fn jq_supports_the_common_language_surface() {
        let structured = JsonOutput::new(
            SAMPLE_FIELDS,
            false,
            Some("map(select(.active) | {name, version}) | sort_by(.version)".into()),
            "sample",
        )
        .unwrap()
        .expect("--jq requests structured output");
        assert_eq!(
            structured.format(&sample_records()).unwrap(),
            "[{\"name\":\"one\",\"version\":1}]\n"
        );

        let defaults = JsonOutput::new(
            SAMPLE_FIELDS,
            false,
            Some(".[0] | [.missing // \"fallback\", keys, @json]".into()),
            "sample",
        )
        .unwrap()
        .expect("--jq requests structured output");
        assert!(defaults.format(&sample_records()).is_ok());
    }

    #[test]
    fn jq_rejects_empty_syntax_and_compile_errors_before_evaluation() {
        assert!(JsonOutput::new(SAMPLE_FIELDS, false, Some(String::new()), "sample").is_err());
        assert!(JsonOutput::new(SAMPLE_FIELDS, false, Some("  ".into()), "sample").is_err());

        let syntax = JsonOutput::new(SAMPLE_FIELDS, false, Some(".name ==".into()), "sample")
            .unwrap_err()
            .to_string();
        assert!(syntax.contains("invalid --jq expression"), "{syntax}");

        let compile = JsonOutput::new(SAMPLE_FIELDS, false, Some("nosuchfilter".into()), "sample")
            .unwrap_err()
            .to_string();
        assert!(compile.contains("invalid --jq expression"), "{compile}");
    }

    #[test]
    fn jq_runtime_errors_are_reported_with_the_expression_and_never_leak_output() {
        let runtime = JsonOutput::new(SAMPLE_FIELDS, false, Some(".name".into()), "sample")
            .unwrap()
            .expect("--jq requests structured output");
        let error = runtime
            .format(&serde_json::json!([1, 2]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("--jq evaluation failed"));
        assert!(error.contains("expression: .name"));
        assert!(error.contains("available top-level fields"));
        assert!(error.contains("name (string: Sample name)"));

        // Later-stage failures discard everything already buffered.
        let partial = JsonOutput::new(
            SAMPLE_FIELDS,
            false,
            Some("(., error(\"boom\"))".into()),
            "sample",
        )
        .unwrap()
        .expect("--jq requests structured output");
        assert!(partial.format(&serde_json::json!(1)).is_err());
    }

    #[test]
    fn jq_syntax_errors_include_expression_and_field_help() {
        let error = JsonOutput::new(SAMPLE_FIELDS, false, Some(". | .name ==)".into()), "sample")
            .unwrap_err()
            .to_string();
        assert!(error.contains("expression: . | .name ==)"), "{error}");
        assert!(error.contains("line 1, column"), "{error}");
        assert!(error.contains("available top-level fields"), "{error}");
    }

    #[test]
    fn long_runtime_errors_are_truncated_on_character_boundaries() {
        let text = "界".repeat(600);
        let truncated = truncate(&text, 500);
        assert_eq!(truncated.chars().count(), 501);
        assert!(truncated.ends_with('…'));
    }

    #[test]
    fn camel_case_handles_repeated_separators_and_unicode() {
        assert_eq!(camel_case("API__LEVEL"), "apiLevel");
        assert_eq!(camel_case("设备 名称"), "设备名称");
        assert_eq!(camel_case("alreadyCamel"), "alreadycamel");
    }

    #[test]
    fn inventory_tables_keep_the_borderless_aligned_layout() {
        assert_eq!(
            table(&["NAME", "STATE"], &[vec!["a".into(), "ok".into()]]),
            " NAME  STATE \n a     ok    "
        );
    }

    #[test]
    fn records_keep_long_unicode_and_multiline_values_readable() {
        let rows = [
            vec![
                "设备".to_owned(),
                "/Applications/DevEco Studio.app/Contents".to_owned(),
                "first\nsecond".to_owned(),
            ],
            vec!["other".to_owned(), String::new(), "ok".to_owned()],
        ];
        assert_eq!(
            records(&["NAME", "ROOT", "STATUS"], &rows),
            "设备\nroot: /Applications/DevEco Studio.app/Contents\nstatus: first\n  second\n\nother\nroot: \nstatus: ok\n"
        );
        assert_eq!(records(&["NAME"], &[]), "");
        assert_eq!(records(&["NAME"], &[vec![]]), "");
        assert_eq!(list_entry("设备", "ok"), "设备 (ok)\n");
        let json = record_values(&["NAME", "ROOT", "STATUS"], &rows);
        assert_eq!(json[0]["status"], "first\nsecond");
        assert_eq!(json[0]["root"], "/Applications/DevEco Studio.app/Contents");
    }

    #[test]
    fn limit_notice_counts_hidden_records_and_pluralises_them() {
        assert_eq!(
            limit_notice(1, 2, "finding", false).as_deref(),
            Some("1 more finding not shown (--limit)\n")
        );
        assert_eq!(
            limit_notice(2, 5, "result", false).as_deref(),
            Some("3 more results not shown (--limit)\n")
        );
        assert_eq!(
            limit_notice(3, 4, "result", false).as_deref(),
            Some("1 more result not shown (--limit)\n")
        );
        // A floor is never worded as an exact figure.
        assert_eq!(
            limit_notice(1, 2, "result", true).as_deref(),
            Some("at least 1 more result not shown (--limit)\n")
        );

        // Nothing withheld: a complete list never grows a noise line.
        assert_eq!(limit_notice(3, 3, "result", false), None);
        assert_eq!(limit_notice(0, 0, "finding", false), None);

        // A zero cap prints nothing, so every match is reported, and "more"
        // would claim a row that was never printed.
        assert_eq!(
            limit_notice(0, 3, "finding", false).as_deref(),
            Some("3 findings not shown (--limit)\n")
        );
        assert_eq!(
            limit_notice(0, 2, "result", true).as_deref(),
            Some("at least 2 results not shown (--limit)\n")
        );
    }

    #[test]
    fn quiet_progress_uses_a_hidden_draw_target() {
        let context = Context {
            verbose: false,
            quiet: true,
            requested_toolchain: None,
            cwd: std::env::current_dir().unwrap(),
            proxy: Default::default(),
            http: Default::default(),
            language_mode: None,
        };
        let progress = Progress::spinner(&context, ProgressStatus::Waiting, "for work");

        assert!(progress.bar.is_hidden());
        progress.clear();
    }

    #[test]
    fn bytes_progress_style_builds_with_percent_and_size_placeholders() {
        // indicatif validates template keys when the style is applied; percent,
        // bytes, and total_bytes only resolve on a bar with a known length.
        let bar = Progress::spinner(
            &Context {
                verbose: false,
                quiet: true,
                requested_toolchain: None,
                cwd: std::env::current_dir().unwrap(),
                proxy: Default::default(),
                http: Default::default(),
                language_mode: None,
            },
            ProgressStatus::Fetching,
            "image",
        );
        bar.set_bytes_progress(
            ProgressStatus::Fetching,
            "image",
            154_664_191,
            2_368_047_697,
        );
        bar.clear();
    }

    #[test]
    fn spinner_precedes_right_aligned_status_text() {
        assert_eq!(SPINNER_TEMPLATE, "{prefix}{spinner} {msg}");
        let style = spinner_style();
        let tick = style.get_tick_str(0);
        assert_eq!(tick.chars().count(), 1);

        let (prefix, message) =
            progress_parts_with_color(ProgressStatus::Waiting, "for emulator", false);
        let progress = format!("{prefix}{tick} {message}");
        let finished = format!("{:>10} emulator", Status::Started);
        let spinner_column = progress
            .chars()
            .position(|character| character == tick.chars().next().unwrap())
            .unwrap();
        let status_column = progress
            .chars()
            .position(|character| character == 'W')
            .unwrap();
        assert_eq!(status_column, spinner_column + 2);
        assert_eq!(Some(status_column), finished.find('S'));
    }

    #[test]
    fn every_progress_status_fits_before_the_shared_message_column() {
        let statuses = [
            ProgressStatus::Checking,
            ProgressStatus::Fetching,
            ProgressStatus::Indexing,
            ProgressStatus::Starting,
            ProgressStatus::Waiting,
        ];
        let style = spinner_style();
        let tick = style.get_tick_str(0);

        for status in statuses {
            assert!(status.to_string().chars().count() <= PROGRESS_STATUS_WIDTH);
            // Alignment is measured on the plain rendering: the ANSI wrapper
            // added by the coloured variant must not widen the column.
            let (prefix, message) = progress_parts_with_color(status, "detail", false);
            let progress = format!("{prefix}{tick} {message}");
            assert_eq!(
                progress
                    .strip_suffix("detail")
                    .expect("progress must end with its detail")
                    .chars()
                    .count(),
                11
            );
        }
    }

    #[test]
    fn live_progress_status_is_styled_like_every_other_status_line() {
        for (status, text, padding) in [
            (ProgressStatus::Fetching, "image", ""),
            (ProgressStatus::Waiting, "for it", " "),
        ] {
            let label = status.to_string();
            // The label must be wrapped in the very same style `write_status`
            // uses, so a running line starts exactly like a finished one.
            let styled = format!("{STATUS_STYLE}{label}{STATUS_STYLE:#}");
            assert!(styled.contains('\u{1b}'), "{styled:?}");

            let (prefix, message) = progress_parts_with_color(status, text, true);
            // Padding comes from the unstyled label, so colour never shifts the
            // message column shared with `write_status`.
            assert_eq!(prefix, padding);
            assert_eq!(message, format!("{styled} {text}"));

            let (prefix, message) = progress_parts_with_color(status, text, false);
            assert_eq!(prefix, padding);
            assert_eq!(message, format!("{label} {text}"));
            assert!(!message.contains('\u{1b}'));
        }
    }

    #[test]
    fn progress_color_follows_the_resolved_anstream_choice() {
        use anstream::ColorChoice;

        // `Auto` never reaches the renderer: `AutoStream::choice` resolves it
        // against the environment (NO_COLOR, CLICOLOR, CLICOLOR_FORCE, CI,
        // TERM) and the terminal before we ever see it. The environment-driven
        // cases are asserted end to end in `tests/progress_color.rs`, which
        // runs the real binary with a per-child environment and a pty instead
        // of mutating this process's global choice or environment.
        for choice in [ColorChoice::Always, ColorChoice::AlwaysAnsi] {
            assert!(color_enabled(choice));
        }
        for choice in [ColorChoice::Never, ColorChoice::Auto] {
            assert!(!color_enabled(choice));
        }
    }

    #[test]
    fn a_phase_line_is_its_message_without_a_status_label_or_ansi() {
        let terminal = indicatif::InMemoryTerm::new(10, 200);
        let progress = Progress::phase_with_draw_target(
            ProgressDrawTarget::term_like(Box::new(terminal.clone())),
            "Loading project",
        );
        let rendered = terminal.contents();
        assert!(rendered.contains("Loading project"), "{rendered:?}");
        for label in ["Starting", "Waiting", "Fetching", "Indexing", "Checking"] {
            assert!(
                !rendered.contains(label),
                "a phase line must not grow a status label: {rendered:?}"
            );
        }
        assert!(!rendered.contains('\u{1b}'), "{rendered:?}");
        progress.clear();
    }

    #[test]
    fn a_checking_bar_shows_the_processed_and_discovered_total() {
        let terminal = indicatif::InMemoryTerm::new(10, 200);
        let progress = Progress::with_draw_target(
            ProgressDrawTarget::term_like(Box::new(terminal.clone())),
            true,
            ProgressStatus::Checking,
            "targets",
        );
        progress.set_progress(ProgressStatus::Checking, "targets", 320, 729);
        let rendered = terminal.contents();
        assert!(rendered.contains("Checking targets"), "{rendered:?}");
        assert!(rendered.contains("320/729"), "{rendered:?}");
        progress.clear();
    }

    #[test]
    fn a_zero_target_run_renders_zero_of_zero_without_dividing_by_zero() {
        let terminal = indicatif::InMemoryTerm::new(10, 200);
        let progress = Progress::with_draw_target(
            ProgressDrawTarget::term_like(Box::new(terminal.clone())),
            true,
            ProgressStatus::Checking,
            "targets",
        );
        progress.set_progress(ProgressStatus::Checking, "targets", 0, 0);
        let rendered = terminal.contents();
        assert!(rendered.contains("0/0"), "{rendered:?}");
        progress.clear();
    }

    #[test]
    fn a_byte_transfer_renders_percent_and_human_readable_sizes() {
        // Render one real frame into an in-memory terminal: this asserts the
        // bytes bar is actually enabled and shows concrete figures, which a
        // hidden draw target cannot prove.
        let terminal = indicatif::InMemoryTerm::new(10, 200);
        let progress = Progress::with_draw_target(
            ProgressDrawTarget::term_like(Box::new(terminal.clone())),
            true,
            ProgressStatus::Fetching,
            "image '7.0.0.107' (phone)",
        );
        progress.set_bytes_progress(
            ProgressStatus::Fetching,
            "image '7.0.0.107' (phone)",
            154_664_191,
            2_368_047_697,
        );

        let rendered = terminal.contents();
        assert!(rendered.contains("Fetching"), "{rendered:?}");
        // 154664191/2368047697 is 6.5%, rendered as a whole number.
        assert!(rendered.contains("7% ("), "{rendered:?}");
        assert!(rendered.contains("147.50 MiB"), "{rendered:?}");
        assert!(rendered.contains("2.21 GiB"), "{rendered:?}");

        progress.clear();
    }

    /// The placeholder names one indicatif template literal declares, in
    /// order and with any format spec (`:24.cyan/blue`) removed.
    fn template_keys(template: &str) -> Vec<&str> {
        let mut keys = Vec::new();
        let mut rest = template;
        while let Some(open) = rest.find('{') {
            let after = &rest[open + 1..];
            // `{{` is an escaped brace, not a placeholder.
            if let Some(stripped) = after.strip_prefix('{') {
                rest = stripped;
                continue;
            }
            let end = after
                .find('}')
                .expect("a built-in template placeholder must be closed");
            keys.push(
                after[..end]
                    .split(':')
                    .next()
                    .expect("splitting always yields one piece"),
            );
            rest = &after[end + 1..];
        }
        keys
    }

    /// Render one real frame of `style` into an in-memory terminal.
    ///
    /// Text is asserted here; the escapes a terminal receives are asserted in
    /// `tests/progress_color.rs`, because `indicatif` paints template colours
    /// through `console`'s process-wide detection, which a unit test cannot
    /// steer without a global override.
    fn render_frame(style: ProgressStyle, message: &str, position: u64, length: u64) -> String {
        let terminal = indicatif::InMemoryTerm::new(10, 200);
        let bar = ProgressBar::with_draw_target(
            Some(length),
            ProgressDrawTarget::term_like(Box::new(terminal.clone())),
        );
        bar.set_style(style);
        bar.set_prefix("        ");
        bar.set_message(message.to_owned());
        bar.set_position(position);

        let rendered = terminal.contents();
        bar.finish_and_clear();
        rendered
    }

    #[test]
    fn a_plain_bar_template_keeps_every_placeholder_of_its_coloured_pair() {
        for (coloured, plain) in [
            (BAR_TEMPLATE, PLAIN_BAR_TEMPLATE),
            (BYTES_BAR_TEMPLATE, PLAIN_BYTES_BAR_TEMPLATE),
        ] {
            assert_eq!(template_keys(coloured), template_keys(plain));
        }
        assert_eq!(
            template_keys(PLAIN_BYTES_BAR_TEMPLATE),
            [
                "prefix",
                "spinner",
                "msg",
                "bar",
                "percent",
                "bytes",
                "total_bytes"
            ]
        );
        // Only the colour spec may be dropped: the plain bar keeps its width.
        assert!(BAR_TEMPLATE.contains("[{bar:24.cyan/blue}]"));
        assert!(PLAIN_BAR_TEMPLATE.contains("[{bar:24}]"));
        assert!(!PLAIN_BAR_TEMPLATE.contains("cyan"));
        assert!(!PLAIN_BYTES_BAR_TEMPLATE.contains("blue"));
    }

    #[test]
    fn the_bar_template_is_plain_exactly_when_hapx_is_not_colouring() {
        assert_eq!(bar_template(true), BAR_TEMPLATE);
        assert_eq!(bar_template(false), PLAIN_BAR_TEMPLATE);
        assert_eq!(bytes_bar_template(true), BYTES_BAR_TEMPLATE);
        assert_eq!(bytes_bar_template(false), PLAIN_BYTES_BAR_TEMPLATE);

        // Every template hapx can select must build a valid style; a typo in
        // either branch would otherwise only panic at runtime.
        for template in [
            bar_template(true),
            bar_template(false),
            bytes_bar_template(true),
            bytes_bar_template(false),
        ] {
            progress_bar_style(template);
        }
    }

    #[test]
    fn the_plain_bars_still_render_their_placeholders() {
        let bar = render_frame(progress_bar_style(bar_template(false)), "image", 12, 24);
        assert!(bar.contains("12/24"), "{bar:?}");
        // Colour is not what separates the two halves: the progress characters
        // still do, in the same frame.
        assert!(bar.contains('='), "{bar:?}");
        assert!(bar.contains('-'), "{bar:?}");

        let bytes = render_frame(
            progress_bar_style(bytes_bar_template(false)),
            "image '7.0.0.107' (phone)",
            154_664_191,
            2_368_047_697,
        );
        // 154664191/2368047697 is 6.5%, rendered as a whole number.
        assert!(bytes.contains("7% ("), "{bytes:?}");
        assert!(bytes.contains("147.50 MiB"), "{bytes:?}");
        assert!(bytes.contains("2.21 GiB"), "{bytes:?}");
    }
}
