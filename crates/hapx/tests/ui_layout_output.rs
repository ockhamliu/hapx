//! Hermetic output-contract tests for `hapx ui layout`, `click` and
//! `screenshot`.
//!
//! A fake `hdc` stands in for a device: it serves one window table, per-window
//! `dumpLayout` payloads and replays the progress lines a real toolchain prints
//! while dumping and receiving a layout, so the caller's stdout can be asserted
//! byte for byte without a device, an SDK or a network. The same fixture serves
//! a screenshot payload, which freezes the device-capture and temporary-file
//! contract after the UI ownership refactor and the element/window
//! selection contract.

#![cfg(unix)]

#[path = "support/coverage_process.rs"]
mod coverage_process;

use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::Output,
};

/// The raw dumpLayout payload the fake device returns for the focus window.
const LAYOUT: &str = r#"{"attributes":{"type":"Column","bounds":"[0,0][1320,2232]"},"children":[{"attributes":{"id":"title","type":"Text","originalText":"Hello","bounds":"[10,20][300,80]"}}]}"#;

/// The exact text `ui layout` renders for [`LAYOUT`], which is the whole
/// default result.
const RENDERED: &str = "Column [0,0,1320,2232]\n  Text#title [10,20,300,80] \"Hello\"\n";

/// The device window table used by most fixtures. `HiddenWindow` has a
/// different TYPE, so `--all-windows` proves it does not reuse the default
/// `window list` filter.
const WINDOWS: &str = "ignored preface\nWindowName DisplayId Pid WinId Type\n\
                       ------------------------------------------------\n\
                       MainWindow 0 100 10 1\n\
                       Settings 0 101 11 1\n\
                       HiddenWindow 0 102 12 0\n\
                       Focus window: 10\n";

const WINDOWS_WITHOUT_FOCUS: &str = "WindowName DisplayId Pid WinId Type\nMainWindow 0 100 10 1\n";

/// A window whose name is the focus id string, next to the row that actually
/// owns that numeric id.
const WINDOWS_WITH_NUMERIC_NAME: &str = "WindowName DisplayId Pid WinId Type\n\
                                        MainWindow 0 100 10 1\n\
                                        10 0 101 12 1\n\
                                        Focus window: 10\n";

const WINDOWS_WITH_UNKNOWN_FOCUS: &str =
    "WindowName DisplayId Pid WinId Type\nMainWindow 0 100 10 1\nFocus window: 99\n";

const NO_WINDOWS: &str = "WindowName DisplayId Pid WinId Type\n";

const FIRST: &str = r#"{"attributes":{"type":"First"}}"#;
const SECOND: &str = r#"{"attributes":{"type":"Second"}}"#;
const THIRD: &str = r#"{"attributes":{"type":"Third"}}"#;

/// Each window carries one element with the same id, in a different subtree.
const SHARED_TEN: &str = r#"{"attributes":{"type":"RootTen"},"children":[{"attributes":{"id":"shared","type":"Text","originalText":"from-ten"}}]}"#;
const SHARED_ELEVEN: &str = r#"{"attributes":{"type":"RootEleven"},"children":[{"attributes":{"type":"Row"},"children":[{"attributes":{"id":"shared","type":"Text","originalText":"from-eleven"}}]}]}"#;
const SHARED_TWELVE: &str = r#"{"attributes":{"type":"RootTwelve"},"children":[{"attributes":{"id":"shared","type":"Button"}}]}"#;

/// The same id on an ancestor, its child and its grandchild.
const NESTED_SAME_ID: &str = r#"{"attributes":{"id":"dup","type":"Column"},"children":[{"attributes":{"id":"dup","type":"Button"},"children":[{"attributes":{"id":"dup","type":"Text"}}]}]}"#;

/// A deep element that a whole-tree `--depth` would have removed before lookup.
const DEEP: &str = r#"{"attributes":{"type":"Root"},"children":[{"attributes":{"type":"Wrapper"},"children":[{"attributes":{"type":"Nested"},"children":[{"attributes":{"id":"deep","type":"Button"},"children":[{"attributes":{"id":"inner","type":"Text"}}]}]}]}]}"#;

const DUMP_LOGS: &str = "DumpLayout saved to:/data/local/tmp/hapx-layout-1.json";
const RECEIVE_LOGS: &str =
    "FileTransfer finish, Size:75057, File count = 1, time:15ms rate:5003.80kB/s";

/// A registered toolchain whose `hdc` is a shell script, plus the temporary
/// directory `hapx` uses for the received dump.
struct Fixture {
    directory: tempfile::TempDir,
    home: PathBuf,
    temp: PathBuf,
    calls: PathBuf,
    windows: PathBuf,
    payloads: PathBuf,
    selected: PathBuf,
    dump: PathBuf,
}

impl Fixture {
    fn new(layout: &str) -> Self {
        Self::build(WINDOWS, &[("10", layout)], layout)
    }

    fn with_payload(payload: &[u8]) -> Self {
        Self::build_bytes(WINDOWS, &[], payload)
    }

    fn with_layouts(windows: &str, payloads: &[(&str, &str)]) -> Self {
        Self::build(windows, payloads, "{}")
    }

    fn build(windows: &str, payloads: &[(&str, &str)], fallback: &str) -> Self {
        Self::build_bytes(windows, payloads, fallback.as_bytes())
    }

    fn build_bytes(windows: &str, payloads: &[(&str, &str)], fallback: &[u8]) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let hdc =
            home.join("data/toolchains/api-fake-clt-1/clt/sdk/default/openharmony/toolchains/hdc");
        fs::create_dir_all(hdc.parent().unwrap()).unwrap();
        fs::write(&hdc, FAKE_HDC).unwrap();
        let mut permissions = fs::metadata(&hdc).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&hdc, permissions).unwrap();

        let windows_path = directory.path().join("windows.txt");
        fs::write(&windows_path, windows).unwrap();
        let payload_directory = directory.path().join("payloads");
        fs::create_dir_all(&payload_directory).unwrap();
        for (window, payload) in payloads {
            fs::write(payload_directory.join(format!("{window}.json")), payload).unwrap();
        }
        let dump = directory.path().join("dump.json");
        fs::write(&dump, fallback).unwrap();
        let temp = directory.path().join("tmp");
        fs::create_dir_all(&temp).unwrap();
        Self {
            calls: directory.path().join("hdc-calls.log"),
            windows: windows_path,
            payloads: payload_directory,
            selected: directory.path().join("selected.payload"),
            directory,
            home,
            temp,
            dump,
        }
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.run_with(arguments, &[])
    }

    /// Run `hapx` with the fake device environment; `overrides` replace the
    /// defaults and are therefore applied last.
    fn run_with(&self, arguments: &[&str], overrides: &[(&str, &str)]) -> Output {
        let mut command = coverage_process::hapx();
        command
            .args(["--color", "never"])
            .args(arguments)
            .env("HAPX_HOME", &self.home)
            .env("HAPX_TOOLCHAIN", "api-fake-clt-1")
            .env("OHOS_HDC_SERVER_PORT", "0")
            .env("TMPDIR", &self.temp)
            .env("HAPX_FAKE_HDC_DUMP", &self.dump)
            .env("HAPX_FAKE_HDC_DUMP_DIR", &self.payloads)
            .env("HAPX_FAKE_HDC_SELECTED", &self.selected)
            .env("HAPX_FAKE_HDC_WINDOWS", &self.windows)
            .env("HAPX_FAKE_HDC_CALLS", &self.calls)
            .env("HAPX_FAKE_HDC_DUMP_LOGS", DUMP_LOGS)
            .env("HAPX_FAKE_HDC_RECV_LOGS", RECEIVE_LOGS)
            .current_dir(self.directory.path());
        for (name, value) in overrides {
            command.env(name, value);
        }
        command.output().expect("hapx should start")
    }

    /// Every argument list the fake tool was invoked with.
    fn calls(&self) -> String {
        fs::read_to_string(&self.calls).unwrap_or_default()
    }

    fn called(&self, needle: &str) -> bool {
        self.calls().contains(needle)
    }

    /// The files hapx left behind in its temporary directory.
    fn leftovers(&self) -> Vec<String> {
        let mut names = fs::read_dir(&self.temp)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    fn path(&self) -> &Path {
        self.directory.path()
    }
}

impl Default for Fixture {
    fn default() -> Self {
        Self::new(LAYOUT)
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn json(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is not JSON: {error}\nstdout: {}\nstderr: {}",
            stdout(output),
            stderr(output)
        )
    })
}

/// A hermetic `hdc`: it prints the same progress lines as the real tool while
/// serving a window table, a per-window dump and its receive, and it records
/// every invocation so tests can assert which mechanism steps ran.
const FAKE_HDC: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$HAPX_FAKE_HDC_CALLS"

case "$*" in
  "list targets")
    if [ -n "$HAPX_FAKE_HDC_EMPTY_RESPONSE" ]; then
      exit 0
    fi
    if [ -n "$HAPX_FAKE_HDC_NO_DEVICES" ]; then
      printf '[Empty]\n'
      exit 0
    fi
    printf 'emulator-5554 Connected\n'
    if [ -n "$HAPX_FAKE_HDC_SECOND_NAME" ]; then
      printf 'emulator-5556 Connected\n'
    fi
    ;;
  *"-t emulator-5556 shell param get ohos.qemu.hvd.name"*)
    printf '%s\n' "$HAPX_FAKE_HDC_SECOND_NAME"
    ;;
  *"param get ohos.qemu.hvd.name"*)
    printf 'TestPhone\n'
    ;;
  *"param get const.product.name"*)
    printf 'TestApp\n'
    ;;
  *"hidumper -s WindowManagerService"*)
    if [ -n "$HAPX_FAKE_HDC_WINDOWS_FAILURE" ]; then
      printf '%s\n' "$HAPX_FAKE_HDC_WINDOWS_FAILURE" >&2
      exit 8
    fi
    cat "$HAPX_FAKE_HDC_WINDOWS"
    ;;
  *"uitest dumpLayout"*)
    if [ -n "$HAPX_FAKE_HDC_DUMP_FAILURE" ]; then
      printf '%s\n' "$HAPX_FAKE_HDC_DUMP_FAILURE"
      printf 'dumpLayout failed on the device\n'
      printf '\n__HAPX_LAYOUT_DUMP_STATUS__ 9\n'
      exit 0
    fi
    window="$(printf '%s\n' "$*" | sed -n 's/.* -w \([0-9][0-9]*\).*/\1/p')"
    if [ -n "$HAPX_FAKE_HDC_MISSING_WINDOW" ] && [ "$window" = "$HAPX_FAKE_HDC_MISSING_WINDOW" ]; then
      printf 'window %s not found\n' "$window"
      printf '\n__HAPX_LAYOUT_DUMP_STATUS__ 9\n'
      exit 0
    fi
    selected="$HAPX_FAKE_HDC_DUMP"
    if [ -n "$window" ] && [ -f "$HAPX_FAKE_HDC_DUMP_DIR/$window.json" ]; then
      selected="$HAPX_FAKE_HDC_DUMP_DIR/$window.json"
    fi
    printf '%s' "$selected" > "$HAPX_FAKE_HDC_SELECTED"
    if [ -n "$HAPX_FAKE_HDC_DUMP_LOGS" ]; then
      printf '%s\n' "$HAPX_FAKE_HDC_DUMP_LOGS"
    fi
    printf '\n__HAPX_LAYOUT_DUMP_STATUS__ 0\n'
    if [ -n "$HAPX_FAKE_HDC_RECV_FAILURE" ]; then
      printf '\n__HAPX_LAYOUT_OUTPUT__\n'
      printf '%s\n' "$HAPX_FAKE_HDC_RECV_FAILURE"
      printf '\n__HAPX_LAYOUT_READ_STATUS__ 10\n'
      exit 0
    fi
    printf '\n__HAPX_LAYOUT_OUTPUT__\n'
    cat "$selected"
    printf '\n__HAPX_LAYOUT_READ_STATUS__ 0\n'
    ;;
  *"command -v base64"*)
    if [ -n "$HAPX_FAKE_HDC_NO_BASE64" ]; then
      printf '__HAPX_SCREENSHOT_BASE64_UNAVAILABLE__\n'
      exit 0
    fi
    if [ -n "$HAPX_FAKE_HDC_SNAPSHOT_FAILURE" ]; then
      printf '%s\n' "$HAPX_FAKE_HDC_SNAPSHOT_FAILURE"
      printf '\n__HAPX_SCREENSHOT_SNAPSHOT_STATUS__ 10\n'
      exit 0
    fi
    printf '\n__HAPX_SCREENSHOT_SNAPSHOT_STATUS__ 0\n'
    printf '\n__HAPX_SCREENSHOT_OUTPUT__\n'
    base64 < "$HAPX_FAKE_HDC_DUMP" | tr -d '\n'
    printf '\n__HAPX_SCREENSHOT_BASE64_STATUS__ 0\n'
    ;;
  *"snapshot_display"*)
    if [ -n "$HAPX_FAKE_HDC_SNAPSHOT_FAILURE" ]; then
      printf '%s\n' "$HAPX_FAKE_HDC_SNAPSHOT_FAILURE" >&2
      exit 10
    fi
    printf '%s' "$HAPX_FAKE_HDC_DUMP" > "$HAPX_FAKE_HDC_SELECTED"
    ;;
  *"file recv"*)
    for local in "$@"; do :; done
    cp "$(cat "$HAPX_FAKE_HDC_SELECTED")" "$local"
    ;;
esac
exit 0
"#;

#[test]
fn default_layout_output_is_the_focus_window_and_never_omits_the_window() {
    let fixture = Fixture::default();
    let output = fixture.run(&["ui", "layout", "--device", "emulator-5554"]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), RENDERED);
    // The tool's progress lines are neither the result nor a diagnostic of a
    // successful run, so a default run stays quiet on stderr as well.
    assert!(output.stderr.is_empty(), "{}", stderr(&output));
    assert!(fixture.leftovers().is_empty(), "{:?}", fixture.leftovers());
    // The focus window is discovered and passed explicitly: the omitted `-w`
    // form is not treated as proof of focus-window semantics.
    assert!(
        fixture.called("hidumper -s WindowManagerService"),
        "{}",
        fixture.calls()
    );
    assert!(fixture.called("dumpLayout"), "{}", fixture.calls());
    assert!(fixture.called("-w 10"), "{}", fixture.calls());
    assert!(!fixture.called("-w 11"), "{}", fixture.calls());
}

#[test]
fn the_focus_window_is_matched_by_numeric_id_not_by_window_name() {
    let fixture =
        Fixture::with_layouts(WINDOWS_WITH_NUMERIC_NAME, &[("10", FIRST), ("12", SECOND)]);
    let output = fixture.run(&["ui", "layout", "--device", "emulator-5554"]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "First []\n");
    assert!(fixture.called("-w 10"), "{}", fixture.calls());
    assert!(!fixture.called("-w 12"), "{}", fixture.calls());
    assert!(fixture.leftovers().is_empty(), "{:?}", fixture.leftovers());
}

#[test]
fn an_unlisted_numeric_focus_id_fails_closed_without_a_dump() {
    let fixture = Fixture::with_layouts(WINDOWS_WITH_UNKNOWN_FOCUS, &[("10", LAYOUT)]);
    let output = fixture.run(&["ui", "layout", "--device", "emulator-5554"]);

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        stderr(&output).contains("window id 99 is not in the device window table"),
        "{}",
        stderr(&output)
    );
    assert!(!fixture.called("dumpLayout"), "{}", fixture.calls());
}

#[test]
fn json_and_jq_reads_the_complete_element_array() {
    let fixture = Fixture::default();
    let json_output = fixture.run(&["ui", "layout", "--device", "emulator-5554", "--json"]);
    assert!(json_output.status.success(), "{}", stderr(&json_output));
    let value = json(&json_output);
    assert!(value.is_array(), "{value}");
    assert_eq!(value[0]["bounds"], serde_json::json!([0, 0, 1320, 2232]));
    assert_eq!(value[0]["children"][0]["id"], "title");

    let jq = fixture.run(&[
        "ui",
        "layout",
        "--device",
        "emulator-5554",
        "--jq",
        ".[].children[].id",
    ]);
    assert!(jq.status.success(), "{}", stderr(&jq));
    assert_eq!(jq.stdout, b"title\n");
    assert!(jq.stderr.is_empty(), "{}", stderr(&jq));
}

#[test]
fn verbose_names_the_external_commands_and_routes_tool_output_to_stderr() {
    let fixture = Fixture::default();
    let output = fixture.run(&["--verbose", "ui", "layout", "--device", "emulator-5554"]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), RENDERED);
    let diagnostics = stderr(&output);
    assert!(diagnostics.contains("hidumper"), "{diagnostics}");
    assert!(diagnostics.contains("uitest dumpLayout"), "{diagnostics}");
    assert!(!diagnostics.contains("file recv"), "{diagnostics}");
    assert!(diagnostics.contains("dumpLayout -p"), "{diagnostics}");
    assert!(diagnostics.contains("-w 10"), "{diagnostics}");
    assert!(
        diagnostics.contains("cat /data/local/tmp/hapx-layout-"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("rm -f /data/local/tmp/hapx-layout-"),
        "{diagnostics}"
    );
    // Verbose keeps what the tool said, but on stderr, where diagnostics live.
    assert!(diagnostics.contains(DUMP_LOGS), "{diagnostics}");
}

#[test]
fn empty_and_multiline_success_logs_do_not_reach_the_result() {
    let fixture = Fixture::default();
    let silent = fixture.run_with(
        &["ui", "layout", "--device", "emulator-5554"],
        &[
            ("HAPX_FAKE_HDC_DUMP_LOGS", ""),
            ("HAPX_FAKE_HDC_RECV_LOGS", ""),
        ],
    );
    assert!(silent.status.success(), "{}", stderr(&silent));
    assert_eq!(stdout(&silent), RENDERED);

    let noisy = fixture.run_with(
        &["ui", "layout", "--device", "emulator-5554"],
        &[
            (
                "HAPX_FAKE_HDC_DUMP_LOGS",
                "DumpLayout saved to:/data/local/tmp/hapx-layout-1.json\nwarning: legacy dump\n",
            ),
            (
                "HAPX_FAKE_HDC_RECV_LOGS",
                "FileTransfer begin\nFileTransfer finish, Size:75057\nTransfer complete\n",
            ),
        ],
    );
    assert!(noisy.status.success(), "{}", stderr(&noisy));
    assert_eq!(stdout(&noisy), RENDERED);
}

#[test]
fn layout_text_that_contains_control_markers_is_preserved() {
    let text = "__HAPX_LAYOUT_DUMP_STATUS__ __HAPX_LAYOUT_OUTPUT__ __HAPX_LAYOUT_READ_STATUS__";
    let layout = format!(r#"{{"attributes":{{"type":"Text","originalText":"{text}"}}}}"#);
    let fixture = Fixture::new(&layout);
    let output = fixture.run(&["ui", "layout", "--device", "emulator-5554"]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), format!("Text [] \"{text}\"\n"));
}

#[test]
fn explicit_window_selects_only_that_window_and_skips_discovery() {
    let fixture = Fixture::with_layouts(WINDOWS, &[("11", SECOND)]);
    let output = fixture.run(&[
        "ui",
        "layout",
        "--window-id",
        "11",
        "--device",
        "emulator-5554",
    ]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "Second []\n");
    assert!(!fixture.called("hidumper"), "{}", fixture.calls());
    assert!(fixture.called("-w 11"), "{}", fixture.calls());
}

#[test]
fn legacy_window_and_element_aliases_keep_the_new_semantics() {
    let fixture = Fixture::with_layouts(WINDOWS, &[("11", SECOND)]);
    let legacy_window = fixture.run(&[
        "ui",
        "layout",
        "--window",
        "11",
        "--element-id",
        "missing",
        "--json",
        "--device",
        "emulator-5554",
    ]);
    assert!(legacy_window.status.success(), "{}", stderr(&legacy_window));
    assert_eq!(json(&legacy_window), serde_json::json!([]));

    let alias = fixture.run(&[
        "ui",
        "layout",
        "--id",
        "title",
        "--json",
        "--device",
        "emulator-5554",
    ]);
    let public = fixture.run(&[
        "ui",
        "layout",
        "--element-id",
        "title",
        "--json",
        "--device",
        "emulator-5554",
    ]);
    assert!(alias.status.success(), "{}", stderr(&alias));
    assert_eq!(alias.stdout, public.stdout);
}

#[test]
fn layout_and_screenshot_use_one_device_capture_call() {
    let layout_fixture = Fixture::default();
    let layout = layout_fixture.run(&[
        "ui",
        "layout",
        "--window-id",
        "10",
        "--device",
        "emulator-5554",
    ]);
    assert!(layout.status.success(), "{}", stderr(&layout));
    let layout_calls = layout_fixture.calls();
    assert_eq!(layout_calls.lines().count(), 2, "{layout_calls}");
    assert!(!layout_calls.contains("file recv"), "{layout_calls}");
    assert!(
        layout_calls.contains("__HAPX_LAYOUT_OUTPUT__"),
        "{layout_calls}"
    );

    let screenshot_fixture = Fixture::with_payload(PNG);
    let screenshot =
        screenshot_fixture.run(&["ui", "screenshot", "--stdout", "--device", "emulator-5554"]);
    assert!(screenshot.status.success(), "{}", stderr(&screenshot));
    let screenshot_calls = screenshot_fixture.calls();
    assert_eq!(screenshot_calls.lines().count(), 2, "{screenshot_calls}");
    assert!(
        !screenshot_calls.contains("file recv"),
        "{screenshot_calls}"
    );
    assert!(
        screenshot_calls.contains("__HAPX_SCREENSHOT_OUTPUT__"),
        "{screenshot_calls}"
    );
}

#[test]
fn all_windows_dumps_every_window_including_non_default_types() {
    let fixture = Fixture::with_layouts(WINDOWS, &[("10", FIRST), ("11", SECOND), ("12", THIRD)]);
    let output = fixture.run(&[
        "ui",
        "layout",
        "--all-windows",
        "--json",
        "--device",
        "emulator-5554",
    ]);

    assert!(output.status.success(), "{}", stderr(&output));
    let value = json(&output);
    let types = value
        .as_array()
        .unwrap()
        .iter()
        .map(|root| root["type"].as_str().unwrap())
        .collect::<Vec<_>>();
    // Window-table order is stable and `HiddenWindow` (TYPE 0) is included:
    // the default `window list` filter is not the all-windows scope.
    assert_eq!(types, ["First", "Second", "Third"]);
    assert_eq!(fixture.calls().lines().count(), 5, "{}", fixture.calls());
    assert!(fixture.called("-w 10"), "{}", fixture.calls());
    assert!(fixture.called("-w 11"), "{}", fixture.calls());
    assert!(fixture.called("-w 12"), "{}", fixture.calls());
    assert!(fixture.leftovers().is_empty(), "{:?}", fixture.leftovers());
}

#[test]
fn element_matches_are_kept_across_windows_and_inside_ancestors() {
    let fixture = Fixture::with_layouts(
        WINDOWS,
        &[
            ("10", SHARED_TEN),
            ("11", SHARED_ELEVEN),
            ("12", SHARED_TWELVE),
        ],
    );
    let output = fixture.run(&[
        "ui",
        "layout",
        "--all-windows",
        "--element-id",
        "shared",
        "--json",
        "--device",
        "emulator-5554",
    ]);

    assert!(output.status.success(), "{}", stderr(&output));
    let value = json(&output);
    assert_eq!(value.as_array().unwrap().len(), 3);
    let texts = value
        .as_array()
        .unwrap()
        .iter()
        .map(|element| element["text"].as_str().unwrap_or(""))
        .collect::<Vec<_>>();
    assert_eq!(texts, ["from-ten", "from-eleven", ""]);

    let text = fixture.run(&[
        "ui",
        "layout",
        "--all-windows",
        "--element-id",
        "shared",
        "--device",
        "emulator-5554",
    ]);
    assert!(text.status.success(), "{}", stderr(&text));
    let rendered = stdout(&text);
    assert_eq!(rendered.matches("Text#shared").count(), 2, "{rendered}");
    assert!(rendered.contains("Button#shared"), "{rendered}");
}

#[test]
fn the_same_id_on_an_ancestor_and_its_descendants_yields_every_element() {
    let fixture = Fixture::with_layouts(WINDOWS, &[("10", NESTED_SAME_ID)]);
    let output = fixture.run(&[
        "ui",
        "layout",
        "--element-id",
        "dup",
        "--json",
        "--device",
        "emulator-5554",
    ]);

    assert!(output.status.success(), "{}", stderr(&output));
    let types = json(&output)
        .as_array()
        .unwrap()
        .iter()
        .map(|element| element["type"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(types, ["Column", "Button", "Text"]);
}

#[test]
fn selection_happens_before_mode_and_depth_are_applied() {
    let fixture = Fixture::with_layouts(WINDOWS, &[("10", DEEP)]);
    let shallow = fixture.run(&[
        "ui",
        "layout",
        "--element-id",
        "deep",
        "--depth",
        "1",
        "--json",
        "--device",
        "emulator-5554",
    ]);
    assert!(shallow.status.success(), "{}", stderr(&shallow));
    let value = json(&shallow);
    assert_eq!(value.as_array().unwrap().len(), 1);
    assert_eq!(value[0]["id"], "deep");
    assert_eq!(value[0]["children"], serde_json::json!([]));

    let simplified = fixture.run(&[
        "ui",
        "layout",
        "--element-id",
        "deep",
        "--mode",
        "simplified",
        "--json",
        "--device",
        "emulator-5554",
    ]);
    assert!(simplified.status.success(), "{}", stderr(&simplified));
    let value = json(&simplified);
    assert_eq!(value[0]["id"], "deep");
    assert_eq!(value[0]["children"][0]["id"], "inner");
}

#[test]
fn no_match_is_a_successful_empty_element_set() {
    let fixture = Fixture::default();
    let json_output = fixture.run(&[
        "ui",
        "layout",
        "--element-id",
        "missing",
        "--json",
        "--device",
        "emulator-5554",
    ]);
    assert!(json_output.status.success(), "{}", stderr(&json_output));
    assert_eq!(json_output.stdout, b"[]\n");

    let text = fixture.run(&[
        "ui",
        "layout",
        "--element-id",
        "missing",
        "--device",
        "emulator-5554",
    ]);
    assert!(text.status.success(), "{}", stderr(&text));
    assert_eq!(stdout(&text), "No matching elements found.\n");

    let empty = fixture.run(&[
        "ui",
        "layout",
        "--element-id",
        "",
        "--json",
        "--device",
        "emulator-5554",
    ]);
    assert!(empty.status.success(), "{}", stderr(&empty));
    assert_eq!(empty.stdout, b"[]\n");
    assert!(fixture.leftovers().is_empty(), "{:?}", fixture.leftovers());
}

#[test]
fn conflicting_window_flags_fail_before_any_external_command() {
    for arguments in [
        vec![
            "ui",
            "layout",
            "--window-id",
            "10",
            "--all-windows",
            "--device",
            "emulator-5554",
        ],
        vec![
            "ui",
            "layout",
            "--window",
            "10",
            "--all-windows",
            "--device",
            "emulator-5554",
        ],
    ] {
        let fixture = Fixture::default();
        let output = fixture.run(&arguments);
        assert!(!output.status.success(), "{arguments:?}");
        assert!(output.stdout.is_empty());
        assert!(
            stderr(&output).contains("cannot be used with"),
            "{}",
            stderr(&output)
        );
        assert!(fixture.calls().is_empty(), "{}", fixture.calls());
    }
}

#[test]
fn invalid_window_selector_is_a_usage_error_before_any_external_command() {
    let fixture = Fixture::default();
    let output = fixture.run(&[
        "ui",
        "layout",
        "--window-id",
        "not-a-number",
        "--device",
        "emulator-5554",
    ]);

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        stderr(&output).contains("invalid value"),
        "{}",
        stderr(&output)
    );
    assert!(fixture.calls().is_empty(), "{}", fixture.calls());
}

#[test]
fn layout_fails_when_the_focus_window_cannot_be_determined() {
    let fixture = Fixture::with_layouts(WINDOWS_WITHOUT_FOCUS, &[("10", LAYOUT)]);
    let output = fixture.run(&["ui", "layout", "--device", "emulator-5554"]);

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        stderr(&output).contains("cannot determine the focus window"),
        "{}",
        stderr(&output)
    );
    assert!(fixture.called("hidumper"), "{}", fixture.calls());
    assert!(!fixture.called("dumpLayout"), "{}", fixture.calls());
}

#[test]
fn window_discovery_failure_propagates_and_runs_no_dump() {
    let fixture = Fixture::default();
    let output = fixture.run_with(
        &["ui", "layout", "--device", "emulator-5554"],
        &[(
            "HAPX_FAKE_HDC_WINDOWS_FAILURE",
            "hidumper service unavailable",
        )],
    );

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let diagnostics = stderr(&output);
    assert!(
        diagnostics.contains("hidumper service unavailable"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("failed"), "{diagnostics}");
    assert!(!fixture.called("dumpLayout"), "{}", fixture.calls());
}

#[test]
fn a_missing_target_window_propagates_the_tool_diagnostic_and_cleans_up() {
    let fixture = Fixture::default();
    let output = fixture.run_with(
        &[
            "ui",
            "layout",
            "--window-id",
            "99",
            "--device",
            "emulator-5554",
        ],
        &[("HAPX_FAKE_HDC_MISSING_WINDOW", "99")],
    );

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let diagnostics = stderr(&output);
    assert!(diagnostics.contains("window 99 not found"), "{diagnostics}");
    assert!(
        fixture.called("rm -f /data/local/tmp/hapx-layout-"),
        "{}",
        fixture.calls()
    );
    assert!(fixture.leftovers().is_empty(), "{:?}", fixture.leftovers());
}

#[test]
fn layout_dump_failure_keeps_the_tool_diagnostic_and_cleans_up() {
    let fixture = Fixture::default();
    let output = fixture.run_with(
        &["ui", "layout", "--device", "emulator-5554"],
        &[(
            "HAPX_FAKE_HDC_DUMP_FAILURE",
            "DumpLayout failed: window 9 not found",
        )],
    );

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let diagnostics = stderr(&output);
    assert!(
        diagnostics.contains("DumpLayout failed: window 9 not found"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("dumpLayout failed on the device"),
        "{diagnostics}"
    );
    assert!(
        fixture.called("rm -f /data/local/tmp/hapx-layout-"),
        "{}",
        fixture.calls()
    );
    assert!(fixture.leftovers().is_empty(), "{:?}", fixture.leftovers());
}

#[test]
fn receive_failure_keeps_the_tool_diagnostic_and_cleans_both_files() {
    let fixture = Fixture::default();
    let output = fixture.run_with(
        &["ui", "layout", "--device", "emulator-5554"],
        &[(
            "HAPX_FAKE_HDC_RECV_FAILURE",
            "FileTransfer failed: connection reset",
        )],
    );

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let diagnostics = stderr(&output);
    assert!(
        diagnostics.contains("FileTransfer failed: connection reset"),
        "{diagnostics}"
    );
    assert!(
        fixture.called("rm -f /data/local/tmp/hapx-layout-"),
        "{}",
        fixture.calls()
    );
    // The fake tool wrote a partial local file before failing; the failed
    // receive must not leave it behind.
    assert!(fixture.leftovers().is_empty(), "{:?}", fixture.leftovers());
}

#[test]
fn invalid_layout_json_is_reported_without_printing_a_result() {
    let fixture = Fixture::new("not json");
    let output = fixture.run(&["ui", "layout", "--device", "emulator-5554"]);

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let diagnostics = stderr(&output);
    assert!(
        diagnostics.contains("device layout dump is not valid JSON"),
        "{diagnostics}"
    );
    assert!(
        fixture.called("rm -f /data/local/tmp/hapx-layout-"),
        "{}",
        fixture.calls()
    );
    assert!(fixture.leftovers().is_empty(), "{:?}", fixture.leftovers());
}

#[test]
fn all_windows_with_no_discovered_windows_is_an_empty_element_set() {
    let fixture = Fixture::with_layouts(NO_WINDOWS, &[]);
    let json_output = fixture.run(&[
        "ui",
        "layout",
        "--all-windows",
        "--json",
        "--device",
        "emulator-5554",
    ]);
    assert!(json_output.status.success(), "{}", stderr(&json_output));
    assert_eq!(json_output.stdout, b"[]\n");

    let text = fixture.run(&["ui", "layout", "--all-windows", "--device", "emulator-5554"]);
    assert!(text.status.success(), "{}", stderr(&text));
    assert_eq!(stdout(&text), "No matching elements found.\n");
    assert!(fixture.called("hidumper"), "{}", fixture.calls());
    assert!(!fixture.called("dumpLayout"), "{}", fixture.calls());
    assert!(fixture.leftovers().is_empty(), "{:?}", fixture.leftovers());
}

#[test]
fn an_invalid_jq_expression_fails_before_any_device_command() {
    let fixture = Fixture::default();
    let output = fixture.run(&["ui", "layout", "--jq", ".[", "--device", "emulator-5554"]);

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(!stderr(&output).is_empty());
    assert!(fixture.calls().is_empty(), "{}", fixture.calls());
}

#[test]
fn an_offline_device_fails_before_window_discovery_or_a_dump() {
    let fixture = Fixture::default();
    let output = fixture.run_with(
        &["ui", "layout", "--device", "emulator-5554"],
        &[("HAPX_FAKE_HDC_NO_DEVICES", "1")],
    );

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        stderr(&output).contains("device 'emulator-5554' was not found"),
        "{}",
        stderr(&output)
    );
    assert!(!fixture.called("hidumper"), "{}", fixture.calls());
    assert!(!fixture.called("dumpLayout"), "{}", fixture.calls());
}

#[test]
fn device_list_reports_an_empty_successful_response_on_stderr() {
    let fixture = Fixture::default();
    let output = fixture.run_with(
        &["device", "list"],
        &[("HAPX_FAKE_HDC_EMPTY_RESPONSE", "1")],
    );

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        stderr(&output).contains("device listing returned no output. Check access and retry."),
        "{}",
        stderr(&output)
    );
}

#[test]
fn window_list_puts_the_window_id_first_and_keeps_json_field_meaning() {
    let fixture = Fixture::default();
    let table = fixture.run(&["ui", "window", "list", "--device", "emulator-5554"]);
    assert!(table.status.success(), "{}", stderr(&table));
    let rendered = stdout(&table);
    let mut lines = rendered.lines();
    let header = lines.next().unwrap();
    assert!(header.trim_start().starts_with("WINDOW ID"), "{header}");
    assert_eq!(
        lines.next().unwrap().split_whitespace().collect::<Vec<_>>(),
        ["10", "MainWindow", "0", "100", "1"]
    );
    // The default listing keeps the historical TYPE filter: two of three rows.
    assert_eq!(rendered.lines().count(), 3, "{rendered}");
    assert!(!fixture.called("dumpLayout"), "{}", fixture.calls());

    let all = fixture.run(&["ui", "window", "list", "--all", "--device", "emulator-5554"]);
    assert!(all.status.success(), "{}", stderr(&all));
    assert_eq!(stdout(&all).lines().count(), 4, "{}", stdout(&all));

    let json_output = fixture.run(&[
        "ui",
        "window",
        "list",
        "--json",
        "--device",
        "emulator-5554",
    ]);
    assert!(json_output.status.success(), "{}", stderr(&json_output));
    let value = json(&json_output);
    assert_eq!(value[0]["windowId"], "10");
    assert_eq!(value[0]["name"], "MainWindow");
    assert_eq!(value[0]["displayId"], "0");
    assert_eq!(value[0]["pid"], "100");
    assert_eq!(value[0]["type"], "1");
    assert_eq!(value[1]["windowId"], "11");

    let jq = fixture.run(&[
        "ui",
        "window",
        "list",
        "--all",
        "--jq",
        ".[].windowId",
        "--device",
        "emulator-5554",
    ]);
    assert!(jq.status.success(), "{}", stderr(&jq));
    assert_eq!(jq.stdout, b"10\n11\n12\n");
}

#[test]
fn window_listing_reads_only_candidate_names_and_dumps_at_most_once() {
    let args = [
        "ui",
        "window",
        "list",
        "--device",
        "TestPhone",
        "--all",
        "--json",
    ];
    let named = Fixture::default();
    let output = named.run_with(&args, &[("HAPX_FAKE_HDC_SECOND_NAME", "OtherPhone")]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(json(&output).as_array().unwrap().len(), 3);
    let selection = [
        "list targets",
        "-t emulator-5554 shell param get ohos.qemu.hvd.name",
        "-t emulator-5556 shell param get ohos.qemu.hvd.name",
    ];
    assert_eq!(
        named.calls().lines().collect::<Vec<_>>(),
        [
            selection[0],
            selection[1],
            selection[2],
            "-t emulator-5554 shell hidumper -s WindowManagerService -a -a",
        ]
    );

    let duplicate = Fixture::default();
    let output = duplicate.run_with(&args, &[("HAPX_FAKE_HDC_SECOND_NAME", "TestPhone")]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("multiple devices named 'TestPhone'"));
    assert!(output.stdout.is_empty());
    assert_eq!(duplicate.calls().lines().collect::<Vec<_>>(), selection);
}

#[test]
fn input_commands_share_the_element_and_window_flags_and_focus_default() {
    let fixture = Fixture::default();
    let output = fixture.run(&[
        "ui",
        "click",
        "--element-id",
        "title",
        "--device",
        "emulator-5554",
    ]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(output.stdout.is_empty());
    assert!(fixture.called("hidumper"), "{}", fixture.calls());
    assert!(fixture.called("-w 10"), "{}", fixture.calls());
    // `title` bounds are [10,20][300,80]; the click target is the shared
    // midpoint ((10+300+1)/2, (20+80+1)/2).
    assert!(
        fixture.called("uitest uiInput click 155 50"),
        "{}",
        fixture.calls()
    );

    let explicit_fixture = Fixture::default();
    let explicit = explicit_fixture.run(&[
        "ui",
        "click",
        "--window",
        "11",
        "--id",
        "title",
        "--device",
        "emulator-5554",
    ]);
    assert!(explicit.status.success(), "{}", stderr(&explicit));
    assert!(
        !explicit_fixture.called("hidumper"),
        "{}",
        explicit_fixture.calls()
    );
    assert!(
        explicit_fixture.called("-w 11"),
        "{}",
        explicit_fixture.calls()
    );
    for (command, action) in [("doubleclick", "doubleClick"), ("longclick", "longClick")] {
        let output = fixture.run(&[
            "ui",
            command,
            "--element-id",
            "title",
            "--device",
            "emulator-5554",
        ]);
        assert!(output.status.success(), "{command}: {}", stderr(&output));
        assert!(
            fixture.called(&format!("uitest uiInput {action} 155 50")),
            "{command}: {}",
            fixture.calls()
        );
    }
    assert!(fixture.leftovers().is_empty(), "{:?}", fixture.leftovers());
}

#[test]
fn text_commands_resolve_the_element_with_the_same_bounds_center() {
    let fixture = Fixture::default();
    let output = fixture.run(&[
        "ui",
        "text",
        "hello",
        "--element-id",
        "title",
        "--device",
        "emulator-5554",
    ]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(output.stdout.is_empty());
    assert!(fixture.called("hidumper"), "{}", fixture.calls());
    assert!(fixture.called("-w 10"), "{}", fixture.calls());
    assert!(
        fixture.called("uitest uiInput inputText 155 50 hello"),
        "{}",
        fixture.calls()
    );

    let explicit = Fixture::default();
    let legacy = explicit.run(&[
        "ui",
        "text",
        "hello",
        "--window",
        "11",
        "--id",
        "title",
        "--device",
        "emulator-5554",
    ]);
    assert!(legacy.status.success(), "{}", stderr(&legacy));
    assert!(!explicit.called("hidumper"), "{}", explicit.calls());
    assert!(explicit.called("-w 11"), "{}", explicit.calls());
    assert!(
        explicit.called("uitest uiInput inputText 155 50 hello"),
        "{}",
        explicit.calls()
    );
    assert!(fixture.leftovers().is_empty(), "{:?}", fixture.leftovers());
}

#[test]
fn click_without_an_element_keeps_the_coordinate_contract() {
    let fixture = Fixture::default();
    let missing_flags = fixture.run(&["ui", "click", "--device", "emulator-5554"]);
    assert!(!missing_flags.status.success());
    assert!(
        stderr(&missing_flags).contains("--element-id"),
        "{}",
        stderr(&missing_flags)
    );

    let coordinates = fixture.run(&["ui", "click", "10", "20", "--device", "emulator-5554"]);
    assert!(coordinates.status.success(), "{}", stderr(&coordinates));
    assert!(
        fixture.called("uitest uiInput click 10 20"),
        "{}",
        fixture.calls()
    );
}

#[test]
fn click_by_missing_or_duplicate_element_fails_without_touching_input() {
    let fixture = Fixture::default();
    let missing = fixture.run(&[
        "ui",
        "click",
        "--element-id",
        "missing",
        "--device",
        "emulator-5554",
    ]);
    assert!(!missing.status.success());
    assert!(missing.stdout.is_empty());
    assert!(
        stderr(&missing).contains("node \"missing\" not found"),
        "{}",
        stderr(&missing)
    );
    assert!(!fixture.called("uiInput"), "{}", fixture.calls());

    let duplicate = Fixture::with_layouts(
        WINDOWS,
        &[(
            "10",
            r#"{"attributes":{"id":"title"},"children":[{"attributes":{"id":"title","bounds":"[0,0][10,10]"}},{"attributes":{"id":"title","bounds":"[5,5][15,15]"}}]}"#,
        )],
    );
    let output = duplicate.run(&["ui", "click", "--id", "title", "--device", "emulator-5554"]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        stderr(&output).contains("multiple nodes found with id \"title\""),
        "{}",
        stderr(&output)
    );
    assert!(!duplicate.called("uiInput"), "{}", duplicate.calls());
    assert!(
        duplicate.leftovers().is_empty(),
        "{:?}",
        duplicate.leftovers()
    );
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfake-screenshot";

#[test]
fn screenshot_stdout_writes_only_the_received_bytes() {
    let fixture = Fixture::with_payload(PNG);
    let output = fixture.run(&["ui", "screenshot", "--stdout", "--device", "emulator-5554"]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(output.stdout, PNG);
    let calls = fixture.calls();
    assert!(calls.contains("snapshot_display"), "{calls}");
    assert!(calls.contains("base64"), "{calls}");
    assert!(!calls.contains("file recv"), "{calls}");
    assert!(
        calls.contains("rm -f /data/local/tmp/hapx-screenshot-"),
        "{calls}"
    );
    assert!(fixture.leftovers().is_empty(), "{:?}", fixture.leftovers());
}

#[test]
fn screenshot_falls_back_to_file_receive_when_device_lacks_base64() {
    let fixture = Fixture::with_payload(PNG);
    let output = fixture.run_with(
        &["ui", "screenshot", "--stdout", "--device", "emulator-5554"],
        &[("HAPX_FAKE_HDC_NO_BASE64", "1")],
    );

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(output.stdout, PNG);
    let calls = fixture.calls();
    assert!(calls.contains("command -v base64"), "{calls}");
    assert!(calls.contains("shell snapshot_display"), "{calls}");
    assert!(calls.contains("file recv"), "{calls}");
    assert_eq!(calls.lines().count(), 5, "{calls}");
    assert!(fixture.leftovers().is_empty(), "{:?}", fixture.leftovers());
}

#[test]
fn screenshot_file_output_is_written_and_cleaned_up() {
    let fixture = Fixture::with_payload(PNG);
    let output = fixture.run(&[
        "ui",
        "screenshot",
        "--path",
        "shot.png",
        "--device",
        "emulator-5554",
    ]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(fs::read(fixture.path().join("shot.png")).unwrap(), PNG);
    assert!(stderr(&output).contains("Saved"), "{}", stderr(&output));
    assert!(fixture.leftovers().is_empty(), "{:?}", fixture.leftovers());
}

#[test]
fn screenshot_format_mismatch_fails_before_writing_the_destination() {
    let fixture = Fixture::with_payload(PNG);
    let output = fixture.run(&[
        "ui",
        "screenshot",
        "--path",
        "shot.jpg",
        "--device",
        "emulator-5554",
    ]);

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        stderr(&output).contains("received screenshot is not a valid JPEG"),
        "{}",
        stderr(&output)
    );
    assert!(!fixture.path().join("shot.jpg").exists());
    assert!(fixture.leftovers().is_empty(), "{:?}", fixture.leftovers());
}
