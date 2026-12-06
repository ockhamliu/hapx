//! Recognition of the upstream emulator's HarmonyOS SDK license gate.
//!
//! `Emulator -install` refuses to download before the HarmonyOS SDK License
//! Agreement is accepted. It asks on stdout with a prompt that carries no
//! newline and prints the whole agreement on stderr, so the gate has to be
//! recognized from the streams: the agreement text must never be forwarded, and
//! the failure hapx reports for it stays short and actionable.

use std::{path::Path, process::ExitStatus};

use anyhow::{Error, Result};

use crate::{context::Context, process};

/// Accept the required HarmonyOS agreements through the resolved toolchain,
/// because the caller passed `--accept-agreements`.
///
/// Upstream prints the agreements while it accepts them, so a clean exit
/// without the refusal line is the only observable success signal.
pub(super) fn accept_agreements(context: &Context, binary: &Path, sdk: &Path) -> Result<()> {
    // The acceptance targets the SDK the caller resolved, exactly like the
    // catalog query and the install it precedes.
    let mut spec = process::CommandSpec::new(binary)
        .args(["-license", "accept"])
        .env("DEVECO_SDK_HOME", sdk);
    // The unified delta keeps an inherited endpoint away from every emulator
    // child, including this one; `--no-proxy` must not leave one behind.
    context.proxy.apply_to(&mut spec);
    let outcome =
        process::stream_with_stdin_spec(context, &spec, process::StreamedStdin::Null, |_| {})?;
    if outcome.succeeded() && !refused(&outcome.stderr) {
        return Ok(());
    }
    Err(acceptance_failure(binary, &outcome.status))
}

/// Accept only when explicitly requested. `-license` alone is a review flow,
/// not a query of acceptance state, so it must not be used as a startup gate.
pub(super) fn accept_start_agreements_if_requested(
    context: &Context,
    binary: &Path,
    sdk: &Path,
    accept: bool,
) -> Result<()> {
    if accept {
        accept_agreements(context, binary, sdk)?;
    }
    Ok(())
}

/// The agreement the upstream emulator refuses to install without.
pub(super) const SDK_LICENSE_NAME: &str = "HarmonyOS SDK License Agreement";

/// The upstream confirmation question. Measured on
/// `api-26.0.0.105-ide-26.0.0.851`: written to stdout without a newline, and
/// exactly 79 bytes including the `(y/N): ` suffix.
const PROMPT_AGREEMENT: &str = "confirm whether agree to the above agreement";

/// Upstream closes the agreement text printed on stderr with this line when the
/// license is not accepted.
const REFUSAL: &str = "Please agree to the agreement first.";

/// How much trailing stdout text is kept so a prompt split across pieces is
/// still recognized.
const PROMPT_WINDOW: usize = 512;

/// Whether `text` carries the upstream agreement confirmation prompt. A bare
/// `(y/N)` is not enough: other upstream questions use the same suffix, so only
/// the agreement wording marks the license gate.
fn is_license_prompt(text: &str) -> bool {
    text.contains(PROMPT_AGREEMENT) && text.contains("(y/N)")
}

/// Whether upstream refused to proceed until the agreement is accepted.
pub(super) fn refused(stderr: &str) -> bool {
    stderr.contains(REFUSAL)
}

/// Whether upstream reported the license gate on stderr: either the refusal
/// line, or the agreement text itself, which `-install` prints only when it
/// refuses to install.
pub(super) fn gate_reported(stderr: &str) -> bool {
    refused(stderr) || stderr.contains(SDK_LICENSE_NAME)
}

/// Whether the license gate was observed, from the streamed stdout prompt or
/// from the captured stderr.
pub(super) fn gate_detected(prompt_seen: bool, stderr: &str) -> bool {
    prompt_seen || gate_reported(stderr)
}

/// The bounded failure reported when upstream refuses to install before the
/// agreement is accepted. It deliberately carries no upstream text.
pub(super) fn failure(binary: &Path) -> Error {
    anyhow::anyhow!(
        "{SDK_LICENSE_NAME} has not been accepted.\n\
         Review and accept the agreement, then retry:\n\
         - run `{} -license accept`, or\n\
         - accept the HarmonyOS SDK agreement in DevEco Studio, or\n\
         - rerun this command with --accept-agreements.",
        binary.display()
    )
}

/// The bounded failure reported when the explicit acceptance step did not
/// succeed. Upstream may print the agreements while accepting them, so only the
/// exit status and the absence of a refusal are reported here.
pub(super) fn acceptance_failure(binary: &Path, status: &ExitStatus) -> Error {
    anyhow::anyhow!(
        "failed to accept HarmonyOS agreements with {} ({})",
        binary.display(),
        process::describe_status(status)
    )
}

/// Accumulates streamed stdout pieces and remembers whether the agreement
/// prompt appeared, including when it arrives in several pieces or only when
/// the stream is flushed.
#[derive(Default)]
pub(super) struct LicensePrompt {
    recent: String,
    seen: bool,
}

impl LicensePrompt {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Feed one stdout piece. The upstream prompt has no newline, so it is
    /// typically released only when the caller flushes its scanner.
    pub(super) fn feed(&mut self, piece: &str) {
        if self.seen {
            return;
        }
        self.recent.push_str(piece);
        let excess = self.recent.chars().count().saturating_sub(PROMPT_WINDOW);
        if excess > 0 {
            self.recent = self.recent.chars().skip(excess).collect();
        }
        self.seen = is_license_prompt(&self.recent);
    }

    /// Whether the agreement prompt has been observed.
    pub(super) fn seen(&self) -> bool {
        self.seen
    }
}

// The prompt constant and the `/bin/sh` failure fixture are Unix-only, so this
// module follows the repository's `all(test, unix)` convention.
#[cfg(all(test, unix))]
mod tests {
    use super::super::testing::MEASURED_PROMPT;
    use super::*;

    #[test]
    fn startup_accepts_only_when_explicitly_requested_without_querying_review_flow() {
        use super::super::testing::{FakeEmulator, context};
        let fake = FakeEmulator::new("", "exit 99", "exit 0");
        accept_start_agreements_if_requested(
            &context(),
            &fake.binary(),
            Path::new("/selected/sdk"),
            false,
        )
        .unwrap();
        assert!(fake.commands().is_empty());
        accept_start_agreements_if_requested(
            &context(),
            &fake.binary(),
            Path::new("/selected/sdk"),
            true,
        )
        .unwrap();
        assert_eq!(fake.commands(), ["-license accept"]);
        assert!(fake.record().contains(&"stdin:EOF".to_owned()));
        assert_eq!(fake.sdk_envs(), ["/selected/sdk"]);
        let fake = FakeEmulator::new("", "exit 99", "cat \"$agreement\" >&2; exit 3");
        let error = accept_start_agreements_if_requested(
            &context(),
            &fake.binary(),
            Path::new("/selected/sdk"),
            true,
        )
        .unwrap_err();
        assert!(!format!("{error:#}").contains("1. Definition"));
        assert_eq!(fake.commands(), ["-license accept"]);
    }

    #[test]
    fn the_measured_prompt_is_recognized_but_a_bare_confirmation_is_not() {
        let mut prompt = LicensePrompt::new();
        prompt.feed(MEASURED_PROMPT);
        assert!(prompt.seen());
        assert_eq!(MEASURED_PROMPT.len(), 79);

        for unrelated in [
            "Do you want to continue? (y/N): ",
            "Are you sure? (y/N): ",
            "Please read carefully and confirm whether agree to the above agreement?",
        ] {
            let mut prompt = LicensePrompt::new();
            prompt.feed(unrelated);
            assert!(!prompt.seen(), "{unrelated:?} is not the license prompt");
        }
    }

    #[test]
    fn a_prompt_split_across_pieces_is_still_recognized() {
        let mut byte_by_byte = LicensePrompt::new();
        for byte in MEASURED_PROMPT.as_bytes().chunks(1) {
            byte_by_byte.feed(&String::from_utf8_lossy(byte));
        }
        assert!(byte_by_byte.seen());

        for split in 0..=MEASURED_PROMPT.len() {
            let (head, tail) = MEASURED_PROMPT.split_at(split);
            let mut prompt = LicensePrompt::new();
            prompt.feed(head);
            if !prompt.seen() {
                prompt.feed(tail);
            }
            assert!(prompt.seen(), "split at {split} must still be recognized");
        }
    }

    #[test]
    fn the_prompt_window_keeps_only_recent_stdout_text() {
        let mut prompt = LicensePrompt::new();
        prompt.feed(&"x".repeat(PROMPT_WINDOW * 2));
        assert!(!prompt.seen());
        prompt.feed(MEASURED_PROMPT);
        assert!(prompt.seen());
        assert!(prompt.recent.chars().count() <= PROMPT_WINDOW);
    }

    #[test]
    fn the_gate_is_reported_by_the_refusal_line_or_the_agreement_title() {
        assert!(gate_reported(&format!("{REFUSAL}\n")));
        assert!(gate_reported(&format!(
            "{SDK_LICENSE_NAME}\n\n1. Definition\n"
        )));
        assert!(gate_detected(true, ""));
        assert!(gate_detected(false, REFUSAL));
        assert!(!gate_detected(false, "image downloaded successfully"));
        assert!(!gate_reported("Please check the downloaded image"));
    }

    #[test]
    fn the_reported_failure_is_bounded_and_actionable() {
        let error = failure(Path::new("/tools/Emulator"));
        let message = format!("{error:#}");

        assert!(message.contains(SDK_LICENSE_NAME));
        assert!(message.contains("/tools/Emulator -license accept"));
        assert!(message.contains("DevEco Studio"));
        assert!(message.contains("--accept-agreements"));
        assert!(message.lines().count() <= 20, "{message}");
        assert!(message.len() <= 4 * 1024, "{message}");
        assert!(!message.contains(REFUSAL));
    }

    #[test]
    fn the_acceptance_failure_names_the_tool_and_status_without_upstream_text() {
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 3"])
            .status()
            .unwrap();
        let error = acceptance_failure(Path::new("/tools/Emulator"), &status);
        let message = format!("{error:#}");

        assert!(message.contains("HarmonyOS agreements"));
        assert!(message.contains("/tools/Emulator"));
        assert!(message.ends_with("(3)"), "{message}");
        assert!(message.lines().count() <= 20, "{message}");
        assert!(message.len() <= 4 * 1024, "{message}");
    }
}
