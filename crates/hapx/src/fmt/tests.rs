// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Unit tests for `hapx fmt` execution and its atomic writer.
//!
//! The writer tests use real temporary files; the executor tests use the same
//! real filesystem but inject the replacement step where a stale file, a
//! mid-write failure or a cancellation must be deterministic rather than a
//! race. End-to-end CLI behavior lives in `tests/fmt_command.rs`.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use super::{
    execute::{self, Error, Mode},
    io::{
        DocumentImage, DocumentSnapshot, FormatIo, ReplaceError, SystemFormatIo, atomic_replace,
        read_document,
    },
};
use crate::formatting::{self, FormatPlan, FormatSelection};

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn write(root: &Path, relative: &str, contents: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

fn project(root: &Path) {
    write(
        root,
        "build-profile.json5",
        "{ modules: [{ name: 'entry', srcPath: './entry' }] }\n",
    );
}

fn module_selection() -> FormatSelection {
    FormatSelection {
        modules: vec!["entry".to_owned()],
        ..FormatSelection::default()
    }
}

fn plan(root: &Path) -> FormatPlan {
    formatting::discover(&module_selection(), &root.canonicalize().unwrap()).unwrap()
}

fn error_text(error: Error) -> String {
    error.to_string()
}

fn temporary_files(root: &Path) -> Vec<PathBuf> {
    fn visit(directory: &Path, found: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        for entry in entries {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                visit(&path, found);
            } else if path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().contains(".hapx-fmt-"))
            {
                found.push(path);
            }
        }
    }

    let mut found = Vec::new();
    visit(root, &mut found);
    found
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

// ---------------------------------------------------------------------------
// Atomic replacement
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn replacement_preserves_content_permissions_and_cleans_its_temporary_file() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("Index.ets");
    fs::write(&path, "const a=1;\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    let image = read_document(&path).unwrap();

    SystemFormatIo
        .replace(&path, b"const a = 1;\n", &image.snapshot)
        .unwrap();

    assert_eq!(fs::read(&path).unwrap(), b"const a = 1;\n");
    assert_eq!(mode(&path), 0o640);
    assert!(temporary_files(directory.path()).is_empty());
}

#[test]
fn a_changed_file_is_stale_and_is_not_overwritten() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("module.json5");
    fs::write(&path, "old\n").unwrap();
    let image = read_document(&path).unwrap();
    fs::write(&path, "new\n").unwrap();

    let error = SystemFormatIo
        .replace(&path, b"formatted\n", &image.snapshot)
        .unwrap_err();

    assert!(matches!(error, ReplaceError::Stale), "{error}");
    assert_eq!(fs::read(&path).unwrap(), b"new\n");
    assert!(temporary_files(directory.path()).is_empty());
}

#[test]
fn a_failed_rename_removes_the_temporary_file_and_keeps_the_target() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("Index.ets");
    fs::write(&path, "old\n").unwrap();
    let image = read_document(&path).unwrap();

    let error = atomic_replace(&path, b"new\n", &image.snapshot, &|_, _| {
        Err(io::Error::other("rename refused"))
    })
    .unwrap_err();

    assert!(error.to_string().contains("rename refused"), "{error}");
    assert_eq!(fs::read(&path).unwrap(), b"old\n");
    assert!(temporary_files(directory.path()).is_empty());
}

#[cfg(unix)]
#[test]
fn a_symlink_target_is_refused_without_touching_the_outside_file() {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let target = directory.path().join("Index.ets");
    let outside_file = outside.path().join("outside.ets");
    fs::write(&target, "old\n").unwrap();
    fs::write(&outside_file, "outside\n").unwrap();
    let image = read_document(&target).unwrap();
    fs::remove_file(&target).unwrap();
    symlink(&outside_file, &target).unwrap();

    let error = SystemFormatIo
        .replace(&target, b"new\n", &image.snapshot)
        .unwrap_err();

    assert!(error.to_string().contains("symbolic link"), "{error}");
    assert_eq!(fs::read(&outside_file).unwrap(), b"outside\n");
    assert!(temporary_files(directory.path()).is_empty());
}

// ---------------------------------------------------------------------------
// Formatting all backends before writing
// ---------------------------------------------------------------------------

#[test]
fn every_backend_is_formatted_and_a_second_run_is_clean() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    let files = [
        ("entry/src/main/ets/Index.ets", "const value   =   1;\n"),
        ("entry/src/main/ets/Types.d.ts", "type Value={a:number};\n"),
        ("entry/src/main/ets/App.ts", "const value:number=1;\n"),
        ("entry/src/main/ets/Legacy.js", "const value=1;\n"),
        ("entry/src/main/module.json5", "{module:{type:'entry'}}\n"),
        (
            "entry/src/main/resources/base/element/string.json",
            "{\"string\":[{\"name\":\"x\",\"value\":\"y\"}]}\n",
        ),
        (
            "entry/src/main/resources/base/profile/rawfile.jsonc",
            "{\"a\":1, // note\n}\n",
        ),
        (
            "entry/src/main/resources/base/profile/theme.xml",
            "<resources><string name=\"x\">hi</string></resources>\n",
        ),
    ];
    for (relative, contents) in files {
        write(root, relative, contents);
    }
    let plan = plan(root);

    let outcome = execute::execute(&plan, Mode::Write, &|| false, &SystemFormatIo).unwrap();

    assert_eq!(outcome.changed.len(), files.len());
    assert_eq!(outcome.written, outcome.changed);
    for (relative, contents) in files {
        let formatted = fs::read_to_string(root.join(relative)).unwrap();
        assert_ne!(formatted, contents, "{relative} must have changed");
    }
    assert_eq!(
        fs::read_to_string(root.join("entry/src/main/ets/Legacy.js")).unwrap(),
        "const value = 1;\n"
    );
    assert!(temporary_files(root).is_empty());

    let again = execute::execute(&plan, Mode::Write, &|| false, &SystemFormatIo).unwrap();
    assert!(again.changed.is_empty());
    assert!(again.written.is_empty());
    assert_eq!(again.planned, files.len());
}

#[test]
fn check_mode_never_writes_and_lists_changed_paths_in_plan_order() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    write(root, "entry/src/main/a.json5", "{a:1}\n");
    write(root, "entry/src/main/ets/b.ets", "const b=1;\n");
    let before = fs::read(root.join("entry/src/main/a.json5")).unwrap();
    let plan = plan(root);

    let outcome = execute::execute(
        &plan,
        Mode::Check { list: true },
        &|| false,
        &SystemFormatIo,
    )
    .unwrap();

    assert_eq!(
        outcome.changed,
        [
            PathBuf::from("entry/src/main/a.json5"),
            PathBuf::from("entry/src/main/ets/b.ets"),
        ]
    );
    assert!(outcome.written.is_empty());
    assert_eq!(
        fs::read(root.join("entry/src/main/a.json5")).unwrap(),
        before
    );
}

#[test]
fn one_bad_candidate_aborts_before_any_write() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    write(root, "entry/src/main/ets/Good.ets", "const good=1;\n");
    write(
        root,
        "entry/src/main/ets/Bad.ets",
        "const broken: number = ;\n",
    );
    let good_before = fs::read(root.join("entry/src/main/ets/Good.ets")).unwrap();
    let bad_before = fs::read(root.join("entry/src/main/ets/Bad.ets")).unwrap();
    let plan = plan(root);

    let error =
        error_text(execute::execute(&plan, Mode::Write, &|| false, &SystemFormatIo).unwrap_err());

    assert!(error.contains("cannot format 1 file(s)"), "{error}");
    assert!(error.contains("Bad.ets"), "{error}");
    assert_eq!(
        fs::read(root.join("entry/src/main/ets/Good.ets")).unwrap(),
        good_before
    );
    assert_eq!(
        fs::read(root.join("entry/src/main/ets/Bad.ets")).unwrap(),
        bad_before
    );
    assert!(temporary_files(root).is_empty());
}

#[test]
fn all_candidate_failures_are_reported_together() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    write(
        root,
        "entry/src/main/ets/One.ets",
        "const one: number = ;\n",
    );
    write(
        root,
        "entry/src/main/ets/Two.ets",
        "const two: number = ;\n",
    );
    let plan = plan(root);

    let error =
        error_text(execute::execute(&plan, Mode::Write, &|| false, &SystemFormatIo).unwrap_err());

    assert!(error.contains("cannot format 2 file(s)"), "{error}");
    assert!(error.contains("One.ets"), "{error}");
    assert!(error.contains("Two.ets"), "{error}");
}

// ---------------------------------------------------------------------------
// Stale, failure sets and cancellation
// ---------------------------------------------------------------------------

struct StaleIo {
    inner: SystemFormatIo,
}

impl FormatIo for StaleIo {
    fn read(&self, path: &Path) -> io::Result<DocumentImage> {
        self.inner.read(path)
    }

    fn replace(
        &self,
        path: &Path,
        contents: &[u8],
        expected: &DocumentSnapshot,
    ) -> Result<(), ReplaceError> {
        fs::write(path, b"external edit\n").unwrap();
        self.inner.replace(path, contents, expected)
    }
}

#[test]
fn an_external_edit_after_read_is_reported_as_a_stale_write() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    write(root, "entry/src/main/ets/Index.ets", "const value=1;\n");
    let plan = plan(root);

    let error = execute::execute(
        &plan,
        Mode::Write,
        &|| false,
        &StaleIo {
            inner: SystemFormatIo,
        },
    )
    .unwrap_err();
    let text = error_text(error);

    assert!(text.contains("stale"), "{text}");
    assert_eq!(
        fs::read(root.join("entry/src/main/ets/Index.ets")).unwrap(),
        b"external edit\n"
    );
    assert!(temporary_files(root).is_empty());
}

struct FailingIo {
    inner: SystemFormatIo,
    fail_at: usize,
    calls: Mutex<usize>,
    replaced: Mutex<Vec<PathBuf>>,
}

impl FormatIo for FailingIo {
    fn read(&self, path: &Path) -> io::Result<DocumentImage> {
        self.inner.read(path)
    }

    fn replace(
        &self,
        path: &Path,
        contents: &[u8],
        expected: &DocumentSnapshot,
    ) -> Result<(), ReplaceError> {
        let mut calls = self.calls.lock().unwrap();
        let call = *calls;
        *calls += 1;
        drop(calls);
        if call == self.fail_at {
            return Err(ReplaceError::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "simulated write failure",
            )));
        }
        self.replaced.lock().unwrap().push(path.to_path_buf());
        self.inner.replace(path, contents, expected)
    }
}

#[test]
fn a_mid_write_failure_reports_exact_written_and_not_written_sets() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    for name in ["a", "b", "c"] {
        write(
            root,
            &format!("entry/src/main/ets/{name}.ets"),
            &format!("const {name}=1;\n"),
        );
    }
    let plan = plan(root);
    let io = FailingIo {
        inner: SystemFormatIo,
        fail_at: 1,
        calls: Mutex::new(0),
        replaced: Mutex::new(Vec::new()),
    };

    let error = execute::execute(&plan, Mode::Write, &|| false, &io).unwrap_err();

    let Error::Write {
        written,
        failed,
        reason,
        not_written,
    } = error
    else {
        panic!("expected a write failure");
    };
    assert_eq!(written, [PathBuf::from("entry/src/main/ets/a.ets")]);
    assert_eq!(failed, PathBuf::from("entry/src/main/ets/b.ets"));
    assert_eq!(
        not_written,
        [
            PathBuf::from("entry/src/main/ets/b.ets"),
            PathBuf::from("entry/src/main/ets/c.ets"),
        ]
    );
    assert!(reason.contains("simulated write failure"), "{reason}");
    assert_eq!(
        *io.replaced.lock().unwrap(),
        [root
            .canonicalize()
            .unwrap()
            .join("entry/src/main/ets/a.ets")]
    );
    assert_eq!(
        fs::read_to_string(root.join("entry/src/main/ets/a.ets")).unwrap(),
        "const a = 1;\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("entry/src/main/ets/b.ets")).unwrap(),
        "const b=1;\n"
    );
    assert!(temporary_files(root).is_empty());
}

struct CancellingIo {
    inner: SystemFormatIo,
    cancelled: Arc<AtomicBool>,
}

impl FormatIo for CancellingIo {
    fn read(&self, path: &Path) -> io::Result<DocumentImage> {
        self.inner.read(path)
    }

    fn replace(
        &self,
        path: &Path,
        contents: &[u8],
        expected: &DocumentSnapshot,
    ) -> Result<(), ReplaceError> {
        self.inner.replace(path, contents, expected)?;
        self.cancelled.store(true, Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn cancellation_before_the_first_write_writes_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    write(root, "entry/src/main/ets/Index.ets", "const value=1;\n");
    let before = fs::read(root.join("entry/src/main/ets/Index.ets")).unwrap();
    let plan = plan(root);

    let error = execute::execute(&plan, Mode::Write, &|| true, &SystemFormatIo).unwrap_err();

    assert!(matches!(error, Error::Cancelled), "{error}");
    assert_eq!(
        fs::read(root.join("entry/src/main/ets/Index.ets")).unwrap(),
        before
    );
}

#[test]
fn cancellation_between_writes_reports_the_partial_set() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    write(root, "entry/src/main/ets/a.ets", "const a=1;\n");
    write(root, "entry/src/main/ets/b.ets", "const b=1;\n");
    let plan = plan(root);
    let cancelled = Arc::new(AtomicBool::new(false));
    let io = CancellingIo {
        inner: SystemFormatIo,
        cancelled: Arc::clone(&cancelled),
    };
    let check = || cancelled.load(Ordering::SeqCst);

    let error = execute::execute(&plan, Mode::Write, &check, &io).unwrap_err();

    let Error::Write {
        written,
        failed,
        reason,
        not_written,
    } = error
    else {
        panic!("expected a write failure");
    };
    assert_eq!(written, [PathBuf::from("entry/src/main/ets/a.ets")]);
    assert_eq!(failed, PathBuf::from("entry/src/main/ets/b.ets"));
    assert_eq!(not_written, [PathBuf::from("entry/src/main/ets/b.ets")]);
    assert!(reason.contains("cancelled"), "{reason}");
    assert!(temporary_files(root).is_empty());
}

struct CountingIo {
    inner: SystemFormatIo,
    replaces: AtomicUsize,
}

impl FormatIo for CountingIo {
    fn read(&self, path: &Path) -> io::Result<DocumentImage> {
        self.inner.read(path)
    }

    fn replace(
        &self,
        path: &Path,
        contents: &[u8],
        expected: &DocumentSnapshot,
    ) -> Result<(), ReplaceError> {
        self.replaces.fetch_add(1, Ordering::SeqCst);
        self.inner.replace(path, contents, expected)
    }
}

#[test]
fn a_candidate_failure_calls_neither_check_nor_write_replacement() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    write(
        root,
        "entry/src/main/ets/Bad.ets",
        "const broken: number = ;\n",
    );
    let plan = plan(root);
    let io = CountingIo {
        inner: SystemFormatIo,
        replaces: AtomicUsize::new(0),
    };

    let _ = execute::execute(&plan, Mode::Check { list: true }, &|| false, &io).unwrap_err();
    assert_eq!(io.replaces.load(Ordering::SeqCst), 0);
}
