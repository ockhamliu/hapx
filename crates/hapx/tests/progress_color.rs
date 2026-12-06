//! The live progress line must follow anstream's colour decision, not a bare
//! `isatty` check — neither its status label nor the
//! indicatif bar body behind it.
//!
//! `indicatif` writes straight to stderr and never consults anstream, while
//! every other hapx status line goes through `anstream::eprintln!`. Its
//! template colours are painted through `console::Style`, which reads
//! `NO_COLOR`, `TERM` and the tty but cannot see hapx's `--color`, so a live
//! line that ignored the switch would colour one line of the output and not
//! the next.
//!
//! These cases spawn the real binary with its own environment and a real pty,
//! because the progress target is only drawn when stderr is a terminal. The
//! environment is per child process, so the assertions cannot race with the
//! rest of the test suite the way in-process `set_var` would.

#![cfg(unix)]

use std::{
    fs,
    os::{
        fd::{AsRawFd as _, FromRawFd as _, OwnedFd},
        unix::fs::PermissionsExt as _,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// The bytes anstream writes before a styled label; asserted as a shape rather
/// than one literal SGR sequence so an anstyle encoding change is not a test
/// failure.
const FETCHING: &[u8] = b"Fetching";

/// The clear indicatif writes before every in-place redraw. It is what makes an
/// updating line possible; it is not part of the line hapx renders, so the
/// assertions below remove the redraw bookkeeping and then demand that the rest
/// of the stream carry no escape at all.
const REDRAW_CLEAR: &str = "\r\u{1b}[2K";

/// The colour `{bar:24.cyan/blue}` paints the filled half with.
const BAR_FILLED: &[u8] = b"\x1b[36m";
/// The colour `{bar:24.cyan/blue}` paints the unfilled half with.
const BAR_UNFILLED: &[u8] = b"\x1b[34m";

fn hapx() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_hapx"))
}

/// A hermetic DevEco-shaped toolchain whose emulator replays the transfer
/// byte sequence a real `Emulator -install` printed: the target
/// line, then in-place `\r` segments, all on stdout.
///
/// One segment is a deliberate format drift — the recorded stream carries
/// `(pos/total bytes)`, while `6.5% (1/2 MB)` switches the unit — so the same
/// fixture can also assert the `--verbose` diagnostic for a progress-shaped
/// segment whose counts no longer parse.
///
/// `-imageList` answers with the phone record for `6.0.2.130`, because a
/// download now resolves the requested version in the catalog before it
/// installs anything, so an empty listing would never reach `-install`.
///
/// Setting `HAPX_TEST_EMULATOR_FAIL` makes `-install` fail after two drawn
/// frames, which the cleanup assertions use to observe a progress line that is
/// cleared instead of left on screen.
fn fixture(root: &Path) -> PathBuf {
    let home = root.join("home");
    let deveco = root.join("deveco");
    for directory in [
        deveco.join("tools/emulator"),
        deveco.join("sdk/default"),
        deveco.join("Resources"),
    ] {
        fs::create_dir_all(directory).unwrap();
    }
    fs::write(
        deveco.join("sdk/default/sdk-pkg.json"),
        r#"{"data":{"version":"6.0.2.130"}}"#,
    )
    .unwrap();
    fs::write(
        deveco.join("Resources/product-info.json"),
        r#"{"version":"6.0.0.851"}"#,
    )
    .unwrap();

    let emulator = deveco.join("tools/emulator/Emulator");
    fs::write(
        &emulator,
        "#!/bin/sh\n\
         case \"$*\" in\n\
         \x20 *-imageList*) printf '[{\"osVersion\":\"HarmonyOS 6.0.2(22)\",\"deviceType\":\"phone\",\"softwareVersion\":\"6.0.2.130\",\"releaseType\":\"Release\",\"upgradable\":false,\"downloaded\":false}]\\n'; exit 0 ;;\n\
         \x20 *-install*)\n\
         \x20   printf 'the image will be download to /tmp/hapx-progress-color/system-image/\\n'\n\
         \x20   printf '\\r0.0%% (1/2 bytes)'; sleep 0.2\n\
         \x20   printf '\\r50.0%% (1/2 bytes)'; sleep 0.2\n\
         \x20   if [ -n \"$HAPX_TEST_EMULATOR_FAIL\" ]; then\n\
         \x20     printf 'the image could not be downloaded\\n' >&2\n\
         \x20     exit 3\n\
         \x20   fi\n\
         \x20   printf '\\r6.5%% (1/2 MB)'; sleep 0.2\n\
         \x20   printf '\\r100.0%% (2/2 bytes)\\n'\n\
         \x20   exit 0 ;;\n\
         esac\n\
         exit 0\n",
    )
    .unwrap();
    fs::set_permissions(&emulator, fs::Permissions::from_mode(0o755)).unwrap();

    let linked = Command::new(hapx())
        .args(["toolchain", "link"])
        .arg(&deveco)
        .env("HAPX_HOME", &home)
        .output()
        .expect("run `hapx toolchain link`");
    assert!(
        linked.status.success(),
        "toolchain link failed: {}",
        String::from_utf8_lossy(&linked.stderr)
    );
    home
}

/// One colour configuration for the download command.
struct Case {
    name: &'static str,
    color: &'static str,
    term: &'static str,
    no_color: bool,
    clicolor: Option<&'static str>,
}

/// The one download command under test, with a clean colour environment the
/// caller then narrows per case.
fn download(home: &Path, color: &str) -> Command {
    let mut command = Command::new(hapx());
    command
        .args([
            "--color",
            color,
            "emulator",
            "image",
            "download",
            "--device-type",
            "phone",
            "--os-version",
            "6.0.2.130",
        ])
        .env("HAPX_HOME", home)
        .env("TERM", "xterm-256color")
        .env_remove("NO_COLOR")
        .env_remove("CLICOLOR")
        .env_remove("CLICOLOR_FORCE")
        .env_remove("CI");
    command
}

fn run(home: &Path, case: &Case) -> Vec<u8> {
    let mut command = download(home, case.color);
    command.env("TERM", case.term);
    if case.no_color {
        command.env("NO_COLOR", "1");
    }
    if let Some(value) = case.clicolor {
        command.env("CLICOLOR", value);
    }
    run_in_pty(command)
}

/// Run a command with stdin/stdout/stderr attached to a fresh pty and return
/// everything it wrote, so the assertions observe what a user sees.
fn run_in_pty(command: Command) -> Vec<u8> {
    let mut master: libc::c_int = -1;
    let mut slave: libc::c_int = -1;
    // SAFETY: `openpty` only writes the two descriptors it is given and reads
    // no pointer we pass as null.
    let opened = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(opened, 0, "openpty failed");
    let master = unsafe { OwnedFd::from_raw_fd(master) };
    let slave = unsafe { OwnedFd::from_raw_fd(slave) };
    // Keep the master out of the child: only the slave ends up inherited.
    // SAFETY: `fcntl` only sets a descriptor flag.
    unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };

    // The child is the only holder of the slave once this scope ends, which is
    // what lets the reader below observe end-of-file.
    let mut child = {
        let mut command = command;
        command
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
        command.spawn().expect("spawn hapx")
    };

    let mut captured = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut buffer = [0u8; 4096];
    loop {
        let mut poll = libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `poll` reads and writes only the single descriptor above.
        let ready = unsafe { libc::poll(&mut poll, 1, 200) };
        if ready > 0 {
            // SAFETY: the buffer is valid for its full length.
            let read =
                unsafe { libc::read(master.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len()) };
            if read > 0 {
                captured.extend_from_slice(&buffer[..read as usize]);
                continue;
            }
            // 0 is end of file; -1 with EIO is how Linux reports a closed pty.
            if read == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EIO) {
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "the child never closed the pty; captured {:?}",
            String::from_utf8_lossy(&captured)
        );
        if child.try_wait().unwrap().is_some() && ready <= 0 {
            break;
        }
    }
    let _ = child.wait();
    captured
}

/// Whether any `Fetching` label in `output` is styled by an SGR wrapper.
///
/// The label must be *deliberately* wrapped: a plain frame is preceded by the
/// spinner and a space, while redraw bookkeeping such as `\r\x1b[2K` also
/// carries escapes, so a "there is an escape nearby" test would be wrong.
fn styled_labels(output: &[u8]) -> usize {
    let mut count = 0;
    let mut offset = 0;
    while let Some(found) = find(&output[offset..], FETCHING) {
        let start = offset + found;
        let end = start + FETCHING.len();
        let opened = start > 0
            && output[start - 1] == b'm'
            && output[start.saturating_sub(12)..start].contains(&0x1b);
        let closed = output.get(end) == Some(&0x1b);
        if opened && closed {
            count += 1;
        }
        offset = end;
    }
    count
}

fn labels(output: &[u8]) -> usize {
    let mut count = 0;
    let mut offset = 0;
    while let Some(found) = find(&output[offset..], FETCHING) {
        count += 1;
        offset += found + FETCHING.len();
    }
    count
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    find(haystack, needle).is_some()
}

/// `output` without indicatif's in-place redraw bookkeeping.
///
/// A live line that wraps or shrinks is redrawn by erasing it (CSI `K`) and
/// moving the cursor over its visual lines (CSI `A`/`B`). That is what makes an
/// updating line possible; it is not part of the line hapx renders. Removing it
/// lets the assertions demand that everything else in the stream — the label,
/// the bar body, the figures — is escape-free.
fn without_redraw_bookkeeping(output: &[u8]) -> Vec<u8> {
    let mut stripped = Vec::with_capacity(output.len());
    let mut index = 0;
    while index < output.len() {
        if output[index] == 0x1b && output.get(index + 1) == Some(&b'[') {
            let mut cursor = index + 2;
            while cursor < output.len() && (0x20..=0x3f).contains(&output[cursor]) {
                cursor += 1;
            }
            if matches!(
                output.get(cursor),
                Some(b'A' | b'B' | b'C' | b'D' | b'J' | b'K')
            ) {
                index = cursor + 1;
                continue;
            }
        }
        stripped.push(output[index]);
        index += 1;
    }
    stripped
}

/// The 24-column bar bodies of the plain frames in `output`.
///
/// A frame with a colour spec (`ESC[36m…`) is not a plain body and is skipped:
/// these are the frames a colour-off run must still draw legibly.
fn plain_bar_bodies(output: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(output)
        .split('[')
        .filter_map(|rest| rest.split_once(']').map(|(body, _)| body.to_owned()))
        .filter(|body| body.chars().count() == 24)
        .filter(|body| body.chars().all(|c| matches!(c, '=' | '>' | '-')))
        .collect()
}

#[test]
fn live_progress_styling_follows_the_same_environment_rules_as_every_status_line() {
    let directory = tempfile::tempdir().unwrap();
    let home = fixture(directory.path());

    let cases = [
        // A real terminal plus an explicit request is the positive control:
        // it proves the pty path renders the label at all.
        Case {
            name: "auto on a colour terminal",
            color: "auto",
            term: "xterm-256color",
            no_color: false,
            clicolor: None,
        },
        Case {
            name: "--color always",
            color: "always",
            term: "xterm-256color",
            no_color: false,
            clicolor: None,
        },
        Case {
            name: "--color never",
            color: "never",
            term: "xterm-256color",
            no_color: false,
            clicolor: None,
        },
        Case {
            name: "NO_COLOR",
            color: "auto",
            term: "xterm-256color",
            no_color: true,
            clicolor: None,
        },
        Case {
            name: "CLICOLOR=0",
            color: "auto",
            term: "xterm-256color",
            no_color: false,
            clicolor: Some("0"),
        },
        Case {
            name: "TERM=dumb",
            color: "auto",
            term: "dumb",
            no_color: false,
            clicolor: None,
        },
    ];

    let mut rendered = 0;
    for case in &cases {
        let output = run(&home, case);
        let count = labels(&output);
        let styled = styled_labels(&output);
        rendered += count;

        if count > 0 {
            assert!(
                output.windows(b"% (".len()).any(|window| window == b"% ("),
                "{}: the bar must still render concrete progress, got {:?}",
                case.name,
                String::from_utf8_lossy(&output)
            );
        }

        let expect_styled = matches!(case.name, "auto on a colour terminal" | "--color always");
        if expect_styled {
            assert!(styled > 0, "{}: the label must be styled", case.name);
            // The bar body carries its own colour spec inside the indicatif
            // template, so the label alone is not enough: the filled and
            // unfilled halves must be painted too.
            for (half, sequence) in [("filled", BAR_FILLED), ("unfilled", BAR_UNFILLED)] {
                assert!(
                    contains(&output, sequence),
                    "{}: the {half} half of the bar must be coloured, got {:?}",
                    case.name,
                    String::from_utf8_lossy(&output)
                );
            }
        } else if case.name == "TERM=dumb" {
            // A terminal that declares no colour support suppresses the whole
            // progress target rather than printing plain text.
            assert_eq!(
                (count, styled),
                (0, 0),
                "{}: no progress output expected",
                case.name
            );
        } else {
            assert!(count > 0, "{}: the label must still render", case.name);
            assert_eq!(
                styled,
                0,
                "{}: the label must not be styled, got {:?}",
                case.name,
                String::from_utf8_lossy(&output)
            );
            // Nothing on the live line may be coloured: neither the label nor
            // the bar body's `ESC[36m`/`ESC[34m`.
            for sequence in [BAR_FILLED, BAR_UNFILLED] {
                assert!(
                    !contains(&output, sequence),
                    "{}: the bar body must not be coloured, got {:?}",
                    case.name,
                    String::from_utf8_lossy(&output)
                );
            }
            let leftover = without_redraw_bookkeeping(&output);
            assert!(
                !leftover.contains(&0x1b),
                "{}: the live line must carry no escape beyond the in-place redraw bookkeeping, got {:?}",
                case.name,
                String::from_utf8_lossy(&output)
            );

            // The filled and unfilled halves stay tellable apart through the
            // progress characters, not through colour.
            let bodies = plain_bar_bodies(&output);
            assert!(
                !bodies.is_empty(),
                "{}: a plain bar frame must still be drawn, got {:?}",
                case.name,
                String::from_utf8_lossy(&output)
            );
            assert!(
                bodies
                    .iter()
                    .any(|body| body.contains('=') && body.contains('-')),
                "{}: the two halves must remain distinguishable, got {bodies:?}",
                case.name
            );
        }
    }

    assert!(
        rendered > 0,
        "no case rendered a progress label; the fixture or pty plumbing is broken"
    );
}

/// A progress-shaped segment whose counts no longer parse must be diagnosable
/// under `--verbose` instead of only stalling the bar, and the
/// same command must stay silent about it otherwise.
#[test]
fn an_unparsed_progress_segment_is_diagnosed_only_under_verbose() {
    let directory = tempfile::tempdir().unwrap();
    let home = fixture(directory.path());
    let drift = "unparsed emulator progress segment: 6.5% (1/2 MB)";

    let verbose = download(&home, "never")
        .arg("--verbose")
        .output()
        .expect("run hapx");
    assert!(
        verbose.status.success(),
        "the download must still succeed: {}",
        String::from_utf8_lossy(&verbose.stderr)
    );
    let stderr = String::from_utf8_lossy(&verbose.stderr);
    assert!(stderr.contains(drift), "expected {drift:?} in {stderr:?}");

    let quiet = download(&home, "never").output().expect("run hapx");
    assert!(quiet.status.success());
    let stderr = String::from_utf8_lossy(&quiet.stderr);
    assert!(
        !stderr.contains("unparsed emulator progress segment"),
        "the diagnostic must be verbose-only, got {stderr:?}"
    );
}

/// A transfer that fails after drawing progress must clear the live line
/// instead of leaving a drawn bar behind, and must not leak escapes past the
/// clear.
#[test]
fn a_failed_transfer_clears_its_live_line_without_leaking_escapes() {
    let directory = tempfile::tempdir().unwrap();
    let home = fixture(directory.path());
    let mut command = download(&home, "never");
    command.env("HAPX_TEST_EMULATOR_FAIL", "1");
    let output = run_in_pty(command);
    let lossy = String::from_utf8_lossy(&output);

    assert!(
        labels(&output) > 0,
        "the bar must have been drawn: {lossy:?}"
    );
    assert!(
        !plain_bar_bodies(&output).is_empty(),
        "the failing transfer must have drawn a bar frame: {lossy:?}"
    );
    let leftover = without_redraw_bookkeeping(&output);
    assert!(
        !leftover.contains(&0x1b),
        "a failed transfer must leave no escape beyond the in-place redraw bookkeeping: {lossy:?}"
    );

    // The last redraw clear erases the frame *before* the failure is reported,
    // so nothing but the error may follow it.
    let tail = lossy
        .rsplit(REDRAW_CLEAR)
        .next()
        .expect("splitting always yields one piece");
    assert!(
        tail.contains("Error"),
        "the failure must still be reported after the clear: {tail:?}"
    );
    assert!(
        plain_bar_bodies(tail.as_bytes()).is_empty(),
        "the progress frame must have been cleared: {tail:?}"
    );
}

// ------------------------------- `hapx check` phases on a real terminal

/// A hermetic HarmonyOS project whose one page has a syntax error, plus the
/// synthetic SDK root `hapx check` analyses against.
fn check_fixture(root: &Path) -> (PathBuf, PathBuf) {
    let project = root.join("project");
    let sdk = root.join("sdk");
    let write = |relative: &str, text: &str| {
        let path = project.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write(
        "build-profile.json5",
        r#"{
  "app": {
    "products": [{ "name": "default", "compileSdkVersion": "5.0.0(12)", "compatibleSdkVersion": "5.0.0(12)" }],
    "buildModeSet": [{ "name": "debug" }]
  },
  "modules": [
    {
      "name": "entry",
      "srcPath": "./entry",
      "targets": [{ "name": "default", "applyToProducts": ["default"] }]
    }
  ]
}
"#,
    );
    write(
        "AppScope/app.json5",
        r#"{
  "app": {
    "bundleName": "com.example.pty",
    "versionCode": 1,
    "versionName": "1.0.0"
  }
}
"#,
    );
    write(
        "oh-package.json5",
        r#"{
  "name": "check-pty",
  "version": "1.0.0",
  "dependencies": {}
}
"#,
    );
    write(
        "entry/src/main/module.json5",
        r#"{
  "module": { "name": "entry", "type": "entry" }
}
"#,
    );
    write(
        "entry/oh-package.json5",
        r#"{ "name": "entry", "version": "1.0.0", "dependencies": {} }
"#,
    );
    write(
        "entry/oh_modules/.ohpm/lock.json5",
        r#"{ packages: {} }
"#,
    );
    write(
        "entry/src/main/ets/pages/Index.ets",
        "const broken: number = ;\n",
    );
    for area in ["openharmony/ets/api", "openharmony/ets/component"] {
        fs::create_dir_all(sdk.join(area)).unwrap();
    }
    fs::create_dir_all(sdk.join("openharmony/ets/api/global")).unwrap();
    fs::write(
        sdk.join("sdk-pkg.json"),
        r#"{"meta":{"version":"1.0.0"},"data":{"apiVersion":"26","platformVersion":"26.0.0"}}"#,
    )
    .unwrap();
    fs::write(
        sdk.join("openharmony/ets/api/@ohos.fixture.d.ts"),
        "declare const example: number;\n",
    )
    .unwrap();
    fs::write(
        sdk.join("openharmony/ets/component/fixture.d.ts"),
        "declare const FixtureComponent: number;\n",
    )
    .unwrap();
    fs::write(
        sdk.join("openharmony/ets/api/global/fixture.d.ts"),
        "declare const fixtureGlobal: number;\n",
    )
    .unwrap();
    (project, sdk)
}

/// A terminal run shows the real phases, reaches `processed/total` once the
/// load discovered the target, streams the completed file's block while the
/// live line is suspended, and still ends with the authoritative result and a
/// cleared line.
#[test]
fn check_draws_its_phases_on_a_terminal_and_clears_them() {
    let root = tempfile::tempdir().expect("temporary fixture");
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let (project, sdk) = check_fixture(root.path());

    let mut command = Command::new(hapx());
    command
        .current_dir(&project)
        .args(["--color", "never", "check", "--sdk-root"])
        .arg(&sdk)
        .env("HOME", &home)
        .env("HAPX_HOME", &home)
        .env("TERM", "xterm-256color");
    let output = run_in_pty(command);
    let text = String::from_utf8_lossy(&output).into_owned();

    // `Finalizing` can be too short-lived for a redraw on a one-target
    // project; the plain `--verbose` test asserts that phase boundary. The
    // terminal facts asserted here are the ones a user must see for a run of
    // any length: initialization, load, plan, checked/total and a cleared line.
    for needle in [
        "Initializing check",
        "Loading project",
        "Planning checks (1 targets)",
        "Checking targets",
        "1/1",
    ] {
        assert!(text.contains(needle), "missing {needle:?} in: {text:?}");
    }
    assert!(
        text.contains("error[1109]: Expression expected."),
        "the streamed block is drawn: {text:?}"
    );
    assert_eq!(
        text.matches("--> entry/src/main/ets/pages/Index.ets:1:24")
            .count(),
        1,
        "the block is streamed once and not repeated by the final result: {text:?}"
    );
    assert!(
        text.contains("1 | const broken: number = ;"),
        "the streamed block carries the check-time excerpt: {text:?}"
    );
    assert!(
        text.contains("1 diagnostic(s) at or above --fail-on error"),
        "the final failure is the authoritative result: {text:?}"
    );
    assert!(
        !text.contains("Finished check"),
        "a failed run has no completion status: {text:?}"
    );
    let stripped = without_redraw_bookkeeping(&output);
    assert!(
        !stripped.contains(&0x1b),
        "`--color never` leaves only in-place redraw bookkeeping: {text:?}"
    );
    let tail = text
        .rsplit(REDRAW_CLEAR)
        .next()
        .expect("splitting always yields one piece");
    assert!(
        tail.contains("1 diagnostic(s) at or above"),
        "the failure summary follows the cleared progress line: {tail:?}"
    );
}
