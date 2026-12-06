//! The CLI contract: the fail-on policy, the stable exit codes, and the
//! warnings a report earns on stderr.
//!
//! The binary (`src/bin/arkts_check.rs`) is a thin adapter over these
//! functions, so the contract is testable without spawning a process and the
//! process-level behaviour is checked end to end in `tests/checker/syntax.rs`
//! and `tests/checker/sdk_root.rs`.
//!
//! # Exit codes
//!
//! | Code | Meaning |
//! | --- | --- |
//! | [`EXIT_OK`] (0) | no diagnostic at or above the `--fail-on` threshold |
//! | [`EXIT_DIAGNOSTICS`] (1) | at least one diagnostic at or above the threshold |
//! | [`EXIT_USAGE`] (2) | usage or project-discovery error: nothing is checked, nothing is written to stdout |
//! | [`EXIT_INTERNAL`] (3) | reserved: an internal failure, or a run that could not produce a complete report |
//!
//! Code 3 is deliberately **not** a fourth kind of diagnostic. It is what a
//! truncated load, an unreadable target, a load failure, a cancelled run, or a
//! profile that
//! reaches an API-gated rule the SDK could not supply a level for earns: the
//! run did something, the answer is a prefix of the project (or of the rule
//! set), and a caller must not read it as "clean" (`docs/arkts-lsp.md`, architecture
//! §13). A caller that only cares about diagnostics can treat 0 and 3 alike
//! ("nothing to fix"); a CI gate must not.
//!
//! # Warnings
//!
//! [`warnings`] is the account of a report that is not complete, plus the
//! project's soft issues; it is the two of them in one list
//! ([`project_issue_warnings`] then [`incomplete_warnings`]), and the SARIF
//! renderer consumes the halves separately because SARIF puts them in two
//! different places. [`sdk_warnings`] is the account of the **SDK
//! environment the session was built with**, which the binary prints before
//! the run: the two reasons a model can hold no package, and an unreadable API
//! level when the active profile does not need it. An unreadable API level
//! that *does* matter is not repeated there — it is the incompleteness
//! [`warnings`] reports.

use crate::analysis::diagnostics::Severity;
use crate::check::render::profile_name;
use crate::check::session::{ApiGate, CheckReport, CheckSession};

/// No diagnostic at or above the `--fail-on` threshold, and the report is
/// complete.
pub const EXIT_OK: i32 = 0;

/// At least one diagnostic at or above the `--fail-on` threshold.
pub const EXIT_DIAGNOSTICS: i32 = 1;

/// Usage error or project-discovery error: the arguments do not name a
/// checkable project. The message goes to stderr, stdout stays empty.
pub const EXIT_USAGE: i32 = 2;

/// Reserved: internal failure, or an incomplete report (a budget-truncated
/// load, an unreadable target, a load failure).
pub const EXIT_INTERNAL: i32 = 3;

/// Which severities fail the run (`--fail-on`).
///
/// `clap::ValueEnum` lets the binary take a `--fail-on` value of this type
/// directly (audit §7.1), so the policy list lives here and nowhere else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum FailOn {
    /// Fail on error diagnostics.
    Error,
    /// Fail on warning and error diagnostics.
    Warning,
    /// Never fail on diagnostics (still incomplete unless the report is
    /// complete).
    None,
}

impl FailOn {
    /// The CLI spelling of this policy.
    pub fn as_str(self) -> &'static str {
        match self {
            FailOn::Error => "error",
            FailOn::Warning => "warning",
            FailOn::None => "none",
        }
    }

    /// The least severe severity that fails, or `None` when nothing does.
    pub fn threshold(self) -> Option<Severity> {
        match self {
            FailOn::Error => Some(Severity::Error),
            FailOn::Warning => Some(Severity::Warning),
            FailOn::None => None,
        }
    }
}

/// The exit code a report earns under `fail_on`.
///
/// An incomplete report always earns [`EXIT_INTERNAL`], whatever the
/// diagnostics say: "I checked everything and it is clean" and "I could not
/// check everything" must not share an exit code.
pub fn exit_code(report: &CheckReport, fail_on: FailOn) -> i32 {
    if !report.is_complete() {
        return EXIT_INTERNAL;
    }
    if report.at_or_above(fail_on.threshold()) {
        EXIT_DIAGNOSTICS
    } else {
        EXIT_OK
    }
}

/// The warnings a run prints on stderr, in a stable order: the environment's
/// soft issues first, then the reasons the report is incomplete.
///
/// Each of these is the account of exactly one term of
/// [`CheckReport::is_complete`] (or of a soft project issue, which is not a
/// completeness term at all): the exit code follows the report, and the
/// warning says why.
///
/// The two halves are also available on their own, because the SARIF renderer
/// ([`crate::check::sarif`]) reports an incompleteness reason and a soft issue
/// in two different SARIF places and at two different levels. The incompleteness
/// half has no other spelling anywhere — those sentences exist only here, so the
/// renderer reads them instead of writing its own; a soft issue already carries
/// its own message ([`CheckIssue::message`]), and the prefix below is this
/// stream's formatting of it rather than a second account.
pub fn warnings(report: &CheckReport) -> Vec<String> {
    let mut warnings = project_issue_warnings(report);
    warnings.extend(incomplete_warnings(report));
    warnings
}

/// The project's discovery issues, in the order discovery reported them.
///
/// A [`ProjectSeverity::Warning`] is **not** a completeness term: nothing was
/// skipped because of it, so a run that only has warnings is still complete and
/// still exits `0`. A [`ProjectSeverity::Error`] is a required project input
/// that exists but could not be read or parsed; it makes
/// [`CheckReport::is_complete`] false and the run exits `3`, while the
/// diagnostics already produced are kept.
pub fn project_issue_warnings(report: &CheckReport) -> Vec<String> {
    report
        .issues()
        .iter()
        .map(|issue| {
            format!(
                "project issue ({}): {}",
                match issue.severity {
                    crate::project::model::ProjectSeverity::Warning => "warning",
                    crate::project::model::ProjectSeverity::Error => "error",
                },
                issue.message
            )
        })
        .collect()
}

/// What the run must say about **itself**, in the documented term order: one
/// message per term of [`CheckReport::is_complete`] that is false.
///
/// A failed input read is one of those terms: the analysis is missing an input
/// it was asked to load, so its answer is not a whole-project claim even when
/// every enumerated target was read. It is still something about the run rather
/// than about the project, so it belongs here and not with the soft project
/// issues. The SARIF renderer reads this list for its
/// `toolExecutionNotifications` and follows [`CheckReport::is_complete`] for
/// `executionSuccessful`, so the two cannot disagree on this term.
pub fn incomplete_warnings(report: &CheckReport) -> Vec<String> {
    let mut warnings = Vec::new();
    if report.truncated() {
        warnings.push(format!(
            "the project load was truncated by the read budget ({} of {} targets checked); \
             the report is a prefix of the project and must not be read as clean",
            report.checked(),
            report.targets()
        ));
    }
    if !report.unreadable().is_empty() {
        warnings.push(format!(
            "{} enumerated target(s) could not be read and were not checked: {}",
            report.unreadable().len(),
            report.unreadable().join(", ")
        ));
    }
    if report.failures() > 0 {
        warnings.push(format!(
            "{} input read(s) failed during the load; a dependency may be missing from the analysis",
            report.failures()
        ));
    }
    let unreadable_inputs = report
        .issues()
        .iter()
        .filter(|issue| issue.severity == crate::project::model::ProjectSeverity::Error)
        .count();
    if unreadable_inputs > 0 {
        warnings.push(format!(
            "{unreadable_inputs} required project input(s) could not be read or parsed; \
             the project model is incomplete and the checks above are not a whole-project \
             claim"
        ));
    }
    if report.api_gate() == ApiGate::UnknownLevel {
        warnings.push(format!(
            "the SDK declares no readable API level (no sdk-pkg.json below the SDK root) while \
             the {} profile enables the API-level-gated ArkUI rules (7011/7013/7014); those \
             rules stayed silent, so this report is incomplete",
            profile_name(report.profile())
        ));
    }
    if report.watcher_degraded() {
        warnings.push(
            "the watched-file policy degraded: the client's event storm exhausted the allowed \
             full flushes, so events it reported were held instead of applied; this report is \
             not a whole-project claim until an explicit project reload recovers the policy"
                .to_string(),
        );
    }
    if report.cancelled() {
        warnings.push(format!(
            "the run was cancelled before every target was reached ({} of {} targets checked); \
             the report is a prefix of the project and must not be read as clean",
            report.checked(),
            report.targets()
        ));
    }
    if let Some(reason) = report.internal_failure() {
        warnings.push(format!(
            "the run could not finish: {reason} ({} of {} targets checked); the report is \
             incomplete and must not be read as clean",
            report.checked(),
            report.targets()
        ));
    }
    warnings
}

/// The SDK-environment warnings one run prints on stderr **before** its
/// report, in a stable order.
///
/// Two cases, and they are different facts:
///
/// * The model indexed **no package**. The reason matters —
///   [`CheckSession::sdk_root_is_dir`] separates "not a directory" from "a
///   directory that declares no SDK package below an accepted subroot" — and
///   the warning says which one it was, so a user is never told a directory is
///   missing when it exists.
/// * The model indexed packages but read **no API level**, and the active
///   profile reaches no API-gated rule. That is a warning and nothing more:
///   the run's answer cannot depend on a level it never needed. When the
///   profile *does* reach such a rule, the level makes the report incomplete
///   and [`incomplete_warnings`] carries the reason instead — printing both
///   would say the same thing twice.
pub fn sdk_warnings(session: &CheckSession) -> Vec<String> {
    let root = session.sdk_root();
    if !session.sdk_available() {
        let reason = if session.sdk_root_is_dir() {
            format!(
                "SDK root {} is a directory but declares no SDK package (tried \
                 {{openharmony,harmonyos}}/ets and ets below it, and below each child \
                 directory)",
                root.display()
            )
        } else {
            format!("SDK root {} is not a directory", root.display())
        };
        return vec![format!(
            "{reason}; no SDK package was indexed and the API-gated rules stay silent"
        )];
    }
    if session.sdk_compile_level().is_none() && !session.profile().reaches_api_gated_rules() {
        return vec![format!(
            "the SDK declares no readable API level (no sdk-pkg.json below the SDK root); the \
             {} profile enables no API-gated rule, so the report is still complete",
            profile_name(session.profile())
        )];
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::check::CheckProfile;
    use crate::check::session::CheckReportBuilder;
    use crate::project::model::ProjectSeverity;

    /// [`warnings`] is the two halves in one list, in the documented order. The
    /// SARIF renderer reads the halves on their own, so the split has to be a
    /// split and not a second account: same strings, same order, same
    /// conditions.
    #[test]
    fn the_warning_list_is_its_two_halves_in_one_order() {
        let cases = [
            CheckReportBuilder::new(CheckProfile::SyntaxOnly)
                .targets(2, 2)
                .build(),
            CheckReportBuilder::new(CheckProfile::SyntaxOnly)
                .targets(2, 2)
                .issues(vec![crate::check::session::CheckIssue {
                    severity: ProjectSeverity::Warning,
                    message: "AppScope/app.json5 is absent".to_string(),
                }])
                .build(),
            CheckReportBuilder::new(CheckProfile::Full)
                .targets(4, 2)
                .unreadable(&["a.ets"])
                .truncated()
                .cancelled()
                .api_gate(ApiGate::UnknownLevel)
                .issues(vec![
                    crate::check::session::CheckIssue {
                        severity: ProjectSeverity::Warning,
                        message: "first".to_string(),
                    },
                    crate::check::session::CheckIssue {
                        severity: ProjectSeverity::Error,
                        message: "second".to_string(),
                    },
                ])
                .build(),
        ];
        for report in &cases {
            let mut halves = project_issue_warnings(report);
            halves.extend(incomplete_warnings(report));
            assert_eq!(warnings(report), halves, "one account, two renderings");
        }
    }

    /// A complete run says nothing about itself; a failed input read is a
    /// completeness term and says exactly which term failed.
    #[test]
    fn a_load_failure_is_a_completeness_term_and_names_itself() {
        let quiet = CheckReportBuilder::new(CheckProfile::SyntaxOnly)
            .targets(2, 2)
            .build();
        assert!(quiet.is_complete());
        assert_eq!(incomplete_warnings(&quiet), Vec::<String>::new());

        let read_failure = CheckReportBuilder::new(CheckProfile::SyntaxOnly)
            .targets(2, 2)
            .load_failures(1)
            .build();
        assert!(
            !read_failure.is_complete(),
            "a failed input read is not a whole-project claim"
        );
        let notices = incomplete_warnings(&read_failure);
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains("input read(s) failed"), "{notices:?}");
        assert_eq!(
            exit_code(&read_failure, FailOn::None),
            EXIT_INTERNAL,
            "no fail-on policy can turn an incomplete run into success"
        );

        let incomplete = CheckReportBuilder::new(CheckProfile::SyntaxOnly)
            .targets(2, 2)
            .truncated()
            .build();
        assert!(!incomplete.is_complete());
        assert_eq!(incomplete_warnings(&incomplete).len(), 1);
    }

    /// The internal-failure term is a completeness term, and its warning is the
    /// reason the run earns code 3: the message names the failed resource and
    /// the checked-of-total shortfall, and no `--fail-on` policy can turn it
    /// into a clean run.
    #[test]
    fn an_internal_failure_is_incomplete_and_its_warning_names_the_reason() {
        let report = CheckReportBuilder::new(CheckProfile::SyntaxOnly)
            .targets(4, 2)
            .internal_failure("worker thread could not be started: too many threads")
            .build();

        assert!(!report.is_complete());
        for policy in [FailOn::Error, FailOn::Warning, FailOn::None] {
            assert_eq!(
                exit_code(&report, policy),
                EXIT_INTERNAL,
                "--fail-on {policy:?} cannot make an internal shortfall clean"
            );
        }
        let warnings = incomplete_warnings(&report);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("worker thread could not be started"),
            "the warning names the failed resource: {warnings:?}"
        );
        assert!(
            warnings[0].contains("2 of 4 targets"),
            "the warning states the shortfall: {warnings:?}"
        );
        assert!(
            warnings[0].contains("incomplete"),
            "the warning says what the state is: {warnings:?}"
        );
    }
}
