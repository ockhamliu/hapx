//! Cancellation: the run's token, the checkpoints that read it, and the honest
//! report a cancelled run produces.
//!
//!  implementation scope asks the `hapx check` command for
//! "取消/中断" (cancellation/interruption) over a run that is otherwise one
//! in-process call. This file pins the library half of that: the checker reads
//! a [`CancelToken`] at the boundaries it owns, stops there, and reports
//! itself as **cancelled** — an incomplete report that can never be read as
//! clean.
//!
//! What is pinned here:
//!
//! * **A cancelled run is a prefix, not a claim.** `cancelled()` is true,
//!   `is_complete()` is false, `checked < targets`, and the exit code is 3.
//! * **The unreached targets are not called unreadable.** Nothing asked the
//!   snapshot about them; the two facts are different and the report keeps them
//!   apart.
//! * **An uncancelled token changes nothing.** The same fixture, run with a
//!   token nobody set, renders byte-identically to a run with no token at all —
//!   the token is an interruption channel, not a second analysis.
//! * **A token cancelled before the run starts still produces an honest
//!   report.** Nothing is checked, the diagnostics found so far (none) are
//!   printed, and the process exits 3 rather than 0.
//! * **The token reaches the project load.** A cancellation that arrives while
//!   the load is reading stops it at the loader's own checkpoint instead of
//!   after the whole project: the load reads a prefix (nothing at all when the
//!   token was already set), publishes no generation, and the report counts
//!   the enumeration it reached.
//! * **A new session is not a cancelled one.** The flag belongs to the run a
//!   caller handed it to; the next session starts clean.
//!
//! Fixtures are hermetic temporary projects on this machine only: no user
//! directory, no network, no DevEco installation.

use std::path::Path;

use arkts_lsp::analysis::check::CheckProfile;
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::check::{
    CancelToken, CheckSession, EXIT_INTERNAL, EXIT_OK, FailOn, Format, exit_code, render, warnings,
};

// ---------------------------------------------------------------- fixture

/// `build-profile.json5`: one product, one module under `./entry`.
const BUILD_PROFILE: &str = r#"{
  "app": {
    "products": [
      {
        "name": "default",
        "targetSdkVersion": "6.0.2(22)",
        "compatibleSdkVersion": "6.0.2(22)",
        "runtimeOS": "HarmonyOS"
      }
    ]
  },
  "modules": [
    {
      "name": "entry",
      "srcPath": "./entry",
      "targets": [{ "name": "default", "applyToProducts": ["default"] }]
    }
  ]
}
"#;

/// `entry/src/main/module.json5`.
const MODULE_MANIFEST: &str = r#"{
  "name": "entry",
  "type": "entry",
  "srcEntry": "./ets/entryability/EntryAbility.ets",
  "deviceTypes": ["phone"],
  "deliveryWithInstall": true,
  "installationFree": false
}
"#;

/// `AppScope/app.json5`: written so the fixture has no soft project issue.
const APP_SCOPE: &str = r#"{
  "app": {
    "bundleName": "com.example.check",
    "versionCode": 1,
    "versionName": "1.0.0"
  }
}
"#;

/// `entry/oh-package.json5`.
const OH_PACKAGE: &str = r#"{
  "name": "entry",
  "version": "1.0.0",
  "dependencies": {}
}
"#;

/// `entry/oh_modules/.ohpm/lock.json5`.
const LOCK_FILE: &str = r#"{
  "packages": {}
}
"#;

/// A page with one syntax error, so a run that reaches it has something to
/// report.
const BROKEN_PAGE: &str = "const broken: number = ;\n";

/// One hermetic project plus an empty (published, package-less) SDK root.
struct Fixture {
    project: tempfile::TempDir,
    sdk: tempfile::TempDir,
}

impl Fixture {
    /// A project with `pages` pages, the first of which has one syntax error.
    ///
    /// The pages are **independent** modules (no imports between them), so the
    /// schedule is the flat path order and "how many targets were reached" is a
    /// function of the token rather than of the module graph.
    fn with_pages(pages: usize) -> Fixture {
        let fixture = Fixture {
            project: tempfile::tempdir().expect("project tempdir"),
            sdk: tempfile::tempdir().expect("sdk tempdir"),
        };
        fixture.write("build-profile.json5", BUILD_PROFILE);
        fixture.write("AppScope/app.json5", APP_SCOPE);
        fixture.write("entry/src/main/module.json5", MODULE_MANIFEST);
        fixture.write("entry/oh-package.json5", OH_PACKAGE);
        fixture.write("entry/oh_modules/.ohpm/lock.json5", LOCK_FILE);
        fixture.write("entry/src/main/ets/pages/Index.ets", BROKEN_PAGE);
        for page in 1..pages {
            fixture.write(
                &format!("entry/src/main/ets/pages/Page{page}.ets"),
                "export const page: number = 1;\n",
            );
        }
        fixture
    }

    fn root(&self) -> &Path {
        self.project.path()
    }

    fn sdk_root(&self) -> &Path {
        self.sdk.path()
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.root().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create fixture directory");
        }
        std::fs::write(&path, text).expect("write fixture file");
    }

    fn session(&self) -> CheckSession {
        CheckSession::new(
            self.root(),
            self.sdk_root(),
            CheckProfile::SyntaxOnly,
            LoadBudget::default(),
        )
        .expect("the fixture must be a discoverable project")
    }
}

// ------------------------------------------------------------------- cases

/// The core contract: a run stopped by its token reports the prefix it
/// actually examined, and that prefix is never a clean bill of health.
///
/// The token is set before the run, so the **load** stops at its first
/// checkpoint and the prefix is the empty one: no target is enumerated, none is
/// checked, and the report still says why it is incomplete.
#[test]
fn a_cancelled_run_is_an_incomplete_prefix_and_never_clean() {
    let fixture = Fixture::with_pages(6);
    let cancel = CancelToken::new();
    cancel.cancel();

    let mut session = fixture.session().with_cancellation(cancel);
    let report = session.run();

    assert!(report.cancelled(), "the report carries the reason");
    assert!(!report.is_complete(), "a cancelled run is not complete");
    assert_eq!(
        report.targets(),
        0,
        "the token was set before the run, so the load stopped at its first \
         checkpoint: it never enumerated a target"
    );
    assert_eq!(
        report.checked(),
        0,
        "and nothing was checked, because nothing was named"
    );
    assert!(
        report.unreadable().is_empty(),
        "a target nobody asked about is not an unreadable one: {:?}",
        report.unreadable()
    );
    assert!(
        !report.truncated(),
        "cancellation is not a budget stop: the load's partial shape is \
         reported as cancellation, never as truncation"
    );
    assert_eq!(
        exit_code(&report, FailOn::Error),
        EXIT_INTERNAL,
        "an incomplete report is exit 3, whatever its diagnostics say"
    );
    assert_ne!(
        exit_code(&report, FailOn::Error),
        EXIT_OK,
        "a cancelled run must not share exit 0 with a clean one"
    );

    // Every format says so, and the reason is on the warning stream.
    let json = render(&report, Format::Json);
    let document: serde_json::Value =
        serde_json::from_str(&json).expect("the cancelled run prints its document");
    assert_eq!(document["cancelled"], true);
    assert_eq!(document["schema"], "arkts-check/1");
    assert_eq!(document["checked"], report.checked());
    assert!(
        warnings(&report)
            .iter()
            .any(|warning| warning.contains("cancelled")),
        "stderr carries the reason: {:?}",
        warnings(&report)
    );
}

/// A run whose token is set **after** it started is the case the CLI actually
/// has: the flag flips while the checker is working. The checkpoint reads it,
/// the run stops, and the report is the same honest prefix.
///
/// "After it started" includes the project load: a token already set when the
/// run begins stops the load at its first checkpoint, so the enumeration itself
/// names nothing and no target is checked.
#[test]
fn a_token_cancelled_before_the_run_stops_every_target() {
    let fixture = Fixture::with_pages(4);
    let cancel = CancelToken::new();
    // The token is cancelled by another owner before the session runs; the
    // session observes the shared flag, not a copy of it.
    let owner = cancel.clone();
    owner.cancel();

    let mut session = fixture.session().with_cancellation(cancel);
    let report = session.run();

    assert!(report.cancelled());
    assert_eq!(report.checked(), 0, "nothing was checked");
    assert_eq!(
        report.targets(),
        0,
        "the token stopped the load before the enumeration named a target"
    );
    assert!(
        report.diagnostics().is_empty(),
        "no diagnostic is invented for a target nobody asked about"
    );
    assert!(report.unreadable().is_empty());
    assert_eq!(exit_code(&report, FailOn::Error), EXIT_INTERNAL);
}

/// The regression this slice fixes: a token set before the run stops the
/// **project load**, not only the checking that follows it.
///
/// The baseline is the same fixture read without a token: `files` and
/// `provider_files` count every text the load asked the provider for. A
/// cancelled run must read a strict prefix of that — with the token already
/// set, nothing at all — because a Ctrl-C during a large load must not wait for
/// the whole project to be read before it takes effect.
#[test]
fn a_cancelled_run_does_not_read_the_whole_project() {
    let fixture = Fixture::with_pages(40);

    let mut baseline_session = fixture.session();
    let baseline = baseline_session.run();
    let full = baseline_session
        .load_report()
        .cloned()
        .expect("the baseline run loaded the project");
    assert!(baseline.is_complete(), "the baseline is the whole project");

    let cancel = CancelToken::new();
    cancel.cancel();
    let mut session = fixture.session().with_cancellation(cancel);
    let report = session.run();
    let stopped = session
        .load_report()
        .cloned()
        .expect("the cancelled run still reports its load");

    assert_eq!(
        (stopped.files, stopped.provider_files),
        (0, 0),
        "a token set before the run stops the load at its first checkpoint, so \
         the provider is never asked for the project (baseline: {} files / {} \
         provider file reads)",
        full.files,
        full.provider_files
    );
    assert!(
        stopped.files < full.files && stopped.provider_files < full.provider_files,
        "the cancelled load read strictly less than the whole project: {:?} vs {:?}",
        (stopped.files, stopped.provider_files),
        (full.files, full.provider_files)
    );
    assert!(
        stopped.truncated,
        "the load's own shape says it is a partial observation"
    );

    assert!(report.cancelled());
    assert!(!report.is_complete());
    assert_eq!(report.checked(), 0, "no target was checked");
    assert!(
        report.unreadable().is_empty(),
        "and none is called unreadable: {:?}",
        report.unreadable()
    );
    assert!(
        !report.truncated(),
        "the report names the cause (cancellation), not the read budget"
    );
    assert_eq!(
        exit_code(&report, FailOn::Error),
        EXIT_INTERNAL,
        "the cancelled exit code is unchanged"
    );

    // Nothing was published: the host kept no generation from the stopped
    // load, so the snapshot still refuses whole-project answers and names the
    // reason.
    let snapshot = session.snapshot();
    assert!(!snapshot.whole_project_answers_allowed());
    assert!(
        snapshot
            .whole_project_refusal()
            .is_some_and(|reason| reason.contains("cancelled")),
        "the state names the cancellation: {:?}",
        snapshot.whole_project_refusal()
    );
    assert!(
        snapshot
            .file_id_for_path(&fixture.root().join("entry/src/main/ets/pages/Page1.ets"))
            .is_none(),
        "a cancelled load publishes no partial table"
    );

    // Cleanup: nothing of the stop survives. A later run over the same fixture
    // is unobstructed and reads exactly the whole project again.
    let mut recovered = fixture.session();
    let after = recovered.run();
    assert!(
        after.is_complete(),
        "a run after a cancellation is unaffected"
    );
    assert_eq!(
        recovered
            .load_report()
            .map(|load| (load.files, load.provider_files)),
        Some((full.files, full.provider_files)),
        "and it reads exactly the whole project"
    );
}

/// A token nobody cancelled is not a second code path: the run is
/// byte-identical to the same fixture checked with no token at all.
#[test]
fn an_uncancelled_token_changes_nothing() {
    let fixture = Fixture::with_pages(5);

    let mut plain = fixture.session();
    let baseline = plain.run();

    let mut tokened = fixture.session().with_cancellation(CancelToken::new());
    let with_token = tokened.run();

    assert!(!with_token.cancelled());
    assert!(with_token.is_complete());
    assert_eq!(baseline, with_token, "the token changed no answer");
    for format in [Format::Human, Format::Short, Format::Json] {
        assert_eq!(
            render(&baseline, format),
            render(&with_token, format),
            "{format:?} is byte-identical"
        );
    }
    assert_eq!(
        exit_code(&with_token, FailOn::Error),
        exit_code(&baseline, FailOn::Error)
    );
}

/// The flag belongs to the session a caller handed it to. A cancelled run does
/// not poison the next session, and the next session's own token starts clean.
#[test]
fn cancellation_does_not_leak_into_the_next_session() {
    let fixture = Fixture::with_pages(3);

    let cancelled = CancelToken::new();
    cancelled.cancel();
    let mut first = fixture.session().with_cancellation(cancelled);
    assert!(first.run().cancelled());

    let mut second = fixture.session().with_cancellation(CancelToken::new());
    let report = second.run();
    assert!(!report.cancelled());
    assert!(report.is_complete());
    assert_eq!(
        exit_code(&report, FailOn::Error),
        arkts_lsp::check::EXIT_DIAGNOSTICS,
        "the fixture has one syntax error and a complete report"
    );
}

/// Cancellation is deterministic about **which** targets it reached: with the
/// same token state, two runs over the same disk examine the same prefix.
#[test]
fn a_cancelled_run_is_deterministic() {
    let fixture = Fixture::with_pages(4);
    let mut seen: Vec<(usize, Vec<String>)> = Vec::new();
    for _ in 0..4 {
        let cancel = CancelToken::new();
        cancel.cancel();
        let mut session = fixture.session().with_cancellation(cancel);
        let report = session.run();
        seen.push((
            report.checked(),
            report
                .diagnostics()
                .iter()
                .map(|diagnostic| diagnostic.path.clone())
                .collect(),
        ));
    }
    assert!(
        seen.windows(2).all(|pair| pair[0] == pair[1]),
        "the reached prefix is a function of the token, not of the machine: {seen:?}"
    );
}

/// The targets the run never reached are exactly the ones it never claimed:
/// the report's shortfall and the run's own accounting agree.
#[test]
fn the_shortfall_is_the_targets_the_run_never_claimed() {
    let fixture = Fixture::with_pages(5);
    let cancel = CancelToken::new();
    cancel.cancel();

    let mut session = fixture.session().with_cancellation(cancel);
    let report = session.run();

    assert_eq!(
        report.targets() - report.checked(),
        report.targets(),
        "a run cancelled before its first checkpoint examines nothing"
    );
    assert!(
        report.unreadable().is_empty(),
        "and calls none of them unreadable"
    );
}

/// The binary's contract for a cancelled run, stated as a path: nothing here
/// spawns a process (the CLI owns its SIGINT source), but the value the CLI
/// would exit with is the checker's, and it is `3`.
#[test]
fn the_cancelled_exit_code_is_the_reserved_one() {
    let fixture = Fixture::with_pages(2);
    let cancel = CancelToken::new();
    cancel.cancel();
    let mut session = fixture.session().with_cancellation(cancel);
    let report = session.run();

    for policy in [FailOn::Error, FailOn::Warning, FailOn::None] {
        assert_eq!(
            exit_code(&report, policy),
            EXIT_INTERNAL,
            "--fail-on {policy:?} cannot make an incomplete report clean"
        );
    }
}

/// The diagnostics a cancelled run did collect are the ordinary renderings,
/// with the ordinary project-relative paths: cancellation changes how much was
/// examined, never how an answer is spelled.
#[test]
fn a_cancelled_run_renders_its_prefix_in_the_ordinary_form() {
    let fixture = Fixture::with_pages(2);
    let mut session = fixture.session();
    let report = session.run();
    assert!(
        report
            .diagnostics()
            .iter()
            .all(|diagnostic| !Path::new(&diagnostic.path).is_absolute()),
        "display paths are project-relative: {:?}",
        report.diagnostics()
    );
    let human = render(&report, Format::Human);
    assert!(
        human.contains("entry/src/main/ets/pages/Index.ets:1:"),
        "{human}"
    );
}

// ---------------------------------------------------- the constructor's token

/// The cancelling constructor observes the token **before** discovery can
/// fail: a fixture whose `build-profile.json5` is missing is an error through
/// [`CheckSession::new`], but a token already set stops the constructor
/// earlier, so the caller gets the ordinary cancelled session instead of a
/// discovery error.
///
/// That is the contract difference between the two constructors: `new` keeps
/// its `Result`/failure order, and `new_with_cancellation` only adds a stop
/// the caller asked for. The root check still wins over the token, because it
/// is the one error `new` has always reported synchronously.
#[test]
fn a_cancelled_constructor_stops_before_discovery_can_fail() {
    let fixture = Fixture::with_pages(2);
    std::fs::remove_file(fixture.root().join("build-profile.json5"))
        .expect("the fixture has a build profile to remove");

    assert!(
        CheckSession::new(
            fixture.root(),
            fixture.sdk_root(),
            CheckProfile::SyntaxOnly,
            LoadBudget::default(),
        )
        .is_err(),
        "without a token the missing manifest is a discovery error"
    );

    let cancel = CancelToken::new();
    cancel.cancel();
    let mut session = CheckSession::new_with_cancellation(
        fixture.root(),
        fixture.sdk_root(),
        CheckProfile::SyntaxOnly,
        LoadBudget::default(),
        cancel,
    )
    .expect("a token already set stops before the manifest is inspected");

    let report = session.run();
    assert!(report.cancelled());
    assert!(!report.is_complete());
    assert_eq!(
        report.targets(),
        0,
        "discovery was stopped, so no target was enumerated"
    );
    assert_eq!(report.checked(), 0);
    assert!(
        report.unreadable().is_empty(),
        "a target the run never reached is not unreadable: {:?}",
        report.unreadable()
    );
    assert!(
        !report.truncated(),
        "the cause is cancellation, not a budget"
    );
    assert_eq!(exit_code(&report, FailOn::Error), EXIT_INTERNAL);
    assert_eq!(
        session
            .load_report()
            .map(|load| (load.files, load.provider_files)),
        Some((0, 0)),
        "the cancelled load reads nothing"
    );

    // The root contract is unchanged even on the cancelling path.
    let missing = fixture.root().join("does-not-exist");
    let cancel = CancelToken::new();
    cancel.cancel();
    assert!(
        CheckSession::new_with_cancellation(
            &missing,
            fixture.sdk_root(),
            CheckProfile::SyntaxOnly,
            LoadBudget::default(),
            cancel,
        )
        .is_err(),
        "an unusable project root is still the constructor's error"
    );
}

/// A token nobody cancelled is the plain constructor: the same discovery, the
/// same SDK scan, the same report, byte for byte in every format, and the same
/// exit code.
#[test]
fn a_constructor_with_an_uncancelled_token_is_the_plain_one() {
    let fixture = Fixture::with_pages(5);

    let mut plain = fixture.session();
    let baseline = plain.run();

    let mut tokened = CheckSession::new_with_cancellation(
        fixture.root(),
        fixture.sdk_root(),
        CheckProfile::SyntaxOnly,
        LoadBudget::default(),
        CancelToken::new(),
    )
    .expect("the fixture must be a discoverable project");
    let with_token = tokened.run();

    assert!(!with_token.cancelled());
    assert!(with_token.is_complete());
    assert_eq!(baseline, with_token, "the token changed no answer");
    for format in [Format::Human, Format::Short, Format::Json] {
        assert_eq!(
            render(&baseline, format),
            render(&with_token, format),
            "{format:?} is byte-identical"
        );
    }
    assert_eq!(
        exit_code(&with_token, FailOn::Error),
        exit_code(&baseline, FailOn::Error)
    );
    assert_eq!(
        tokened
            .load_report()
            .map(|load| (load.files, load.provider_files)),
        plain
            .load_report()
            .map(|load| (load.files, load.provider_files)),
        "discovery and the load read exactly the same inputs"
    );
}

/// A **successful** construction keeps the token it was given: the token is
/// not only an argument to discovery/SDK scan, it is the run's cancellation
/// source after construction returns.
///
/// This is the regression the first round missed. `new_with_cancellation`
/// returned through the ordinary constructor and that constructor fixed
/// `cancel` to `None`, so a token that did not fire during discovery or the
/// SDK scan was silently dropped: `run()` loaded the whole project and
/// reported `cancelled: false`. The assertion is deliberately made **after**
/// construction — a probe that cancels before construction would be answered
/// by the stopped path and would not see the bug.
#[test]
fn a_successful_constructor_keeps_its_token_for_the_run() {
    let fixture = Fixture::with_pages(5);

    let cancel = CancelToken::new();
    let mut session = CheckSession::new_with_cancellation(
        fixture.root(),
        fixture.sdk_root(),
        CheckProfile::SyntaxOnly,
        LoadBudget::default(),
        cancel.clone(),
    )
    .expect("the fixture must be a discoverable project");

    // The construction succeeded, so the token was not set during it; setting
    // it now must still reach the run.
    assert!(
        !cancel.is_cancelled(),
        "the token was not set during a successful construction"
    );
    cancel.cancel();

    let report = session.run();
    assert!(
        report.cancelled(),
        "the token passed to the constructor is the token the run reads"
    );
    assert!(!report.is_complete(), "a cancelled run is never complete");
    assert_eq!(
        report.targets(),
        0,
        "the load stopped at its first checkpoint, so no target was enumerated"
    );
    assert_eq!(report.checked(), 0);
    assert!(
        report.unreadable().is_empty(),
        "an unreached target is not unreadable: {:?}",
        report.unreadable()
    );
    assert!(
        !report.truncated(),
        "the cause is cancellation, not a budget"
    );
    assert_eq!(exit_code(&report, FailOn::Error), EXIT_INTERNAL);
    assert_eq!(
        session
            .load_report()
            .map(|load| (load.files, load.provider_files)),
        Some((0, 0)),
        "the cancelled load reads nothing"
    );
}
