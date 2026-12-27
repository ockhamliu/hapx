use std::{cell::RefCell, collections::VecDeque, path::PathBuf};

use anyhow::Result;

use crate::{context::Context, process};

pub(super) struct CaptureExecutor {
    pub(super) commands: RefCell<Vec<process::CommandSpec>>,
    results: RefCell<VecDeque<Result<String>>>,
}

impl CaptureExecutor {
    pub(super) fn with_results(results: impl IntoIterator<Item = Result<String>>) -> Self {
        Self {
            commands: RefCell::new(Vec::new()),
            results: RefCell::new(results.into_iter().collect()),
        }
    }
}

impl process::CommandExecutor for CaptureExecutor {
    fn run(&self, _context: &Context, _spec: &process::CommandSpec) -> Result<()> {
        unreachable!("emulator discovery only captures command output")
    }

    fn capture(&self, _context: &Context, spec: &process::CommandSpec) -> Result<String> {
        self.commands.borrow_mut().push(spec.clone());
        self.results
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| Ok(String::new()))
    }

    fn replace(&self, _context: &Context, _spec: &process::CommandSpec) -> Result<()> {
        unreachable!("emulator discovery only captures command output")
    }
}

pub(super) fn context() -> Context {
    Context {
        verbose: false,
        quiet: true,
        requested_toolchain: None,
        cwd: PathBuf::from("/workspace"),
        proxy: Default::default(),
        http: Default::default(),
        language_mode: None,
    }
}

/// The stdout prompt upstream `Emulator -install` writes when the HarmonyOS SDK
/// agreement is not accepted: exactly 79 bytes, with no newline.
#[cfg(unix)]
pub(super) const MEASURED_PROMPT: &str =
    "Please read carefully and confirm whether agree to the above agreement? (y/N): ";

/// The measured stderr size of that run: the agreement text plus the refusal
/// line.
#[cfg(unix)]
pub(super) const MEASURED_STDERR_BYTES: usize = 17_487;

/// A hermetic stand-in for the upstream `Emulator`.
///
/// Every invocation and every byte the tool reads from stdin is recorded, so a
/// test can assert which external commands hapx ran and that it never answered
/// an upstream prompt on the caller's behalf.
#[cfg(unix)]
pub(super) struct FakeEmulator {
    directory: tempfile::TempDir,
}

#[cfg(unix)]
impl FakeEmulator {
    /// Build a fake tool that prints `image_list` for `-imageList`, runs
    /// `license_body` for `-license`, and `install_body` otherwise. The bodies
    /// may use `$agreement` (the measured gate stderr), `$terms` (the agreement
    /// text alone) and `$record`.
    pub(super) fn new(image_list: &str, install_body: &str, license_body: &str) -> Self {
        Self::with_image_list_status(image_list, 0, install_body, license_body)
    }

    /// Like [`Self::new`], but the catalog query exits with `status` and reports
    /// the failure on stderr, for the query-failure path.
    pub(super) fn with_image_list_status(
        image_list: &str,
        status: u8,
        install_body: &str,
        license_body: &str,
    ) -> Self {
        use std::{fs, os::unix::fs::PermissionsExt};

        let directory = tempfile::tempdir().unwrap();
        let record = directory.path().join("record");
        let agreement = directory.path().join("agreement.txt");
        let terms = directory.path().join("terms.txt");
        fs::write(&agreement, measured_agreement()).unwrap();
        fs::write(&terms, agreement_terms()).unwrap();
        let image_list_failure = if status == 0 {
            String::new()
        } else {
            "printf 'image list query failed\\n' >&2\n".to_owned()
        };
        let source = format!(
            "#!/bin/sh\n\
             record='{record_path}'\n\
             agreement='{agreement_path}'\n\
             terms='{terms_path}'\n\
             image_list='{image_list}'\n\
             printf '%s\\n' \"$*\" >> \"$record\"\n\
             printf 'invocation\\n' >> \"$record\"\n\
             for argument in \"$@\"; do printf 'arg:%s\\n' \"$argument\" >> \"$record\"; done\n\
             printf 'env:%s\\n' \"${{DEVECO_SDK_HOME:-missing}}\" >> \"$record\"\n\
             case \"$1\" in\n\
               -imageList) printf '%s' \"$image_list\"; {image_list_failure}exit {image_list_status} ;;\n\
             esac\n\
             case \"$1\" in\n\
               -license|-install) if read -r line; then printf 'stdin:%s\\n' \"$line\" >> \"$record\"; \
               else printf 'stdin:EOF\\n' >> \"$record\"; fi ;;\n\
             esac\n\
             case \"$1\" in\n\
               -license) {license_body} ;;\n\
             esac\n\
             {install_body}\n",
            record_path = record.display(),
            agreement_path = agreement.display(),
            terms_path = terms.display(),
            image_list_status = status,
        );
        let script = directory.path().join("Emulator");
        fs::write(&script, source).unwrap();
        let mut permissions = fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script, permissions).unwrap();
        Self { directory }
    }

    /// The fake tool, usable wherever hapx expects the emulator binary.
    pub(super) fn binary(&self) -> PathBuf {
        self.directory.path().join("Emulator")
    }

    /// Every recorded line: one `<arguments>` line per invocation, plus one
    /// `stdin:<text>` line per upstream stdin read.
    pub(super) fn record(&self) -> Vec<String> {
        std::fs::read_to_string(self.directory.path().join("record"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The recorded external invocations, in order, as the shell joined them.
    pub(super) fn commands(&self) -> Vec<String> {
        self.record()
            .into_iter()
            .filter(|line| {
                !line.starts_with("stdin:")
                    && line != "invocation"
                    && !line.starts_with("arg:")
                    && !line.starts_with("env:")
            })
            .collect()
    }

    /// The `DEVECO_SDK_HOME` the fake tool actually saw, one entry per recorded
    /// invocation in order. `missing` proves the variable was absent from the
    /// child environment, so an assertion on the selected SDK path cannot be
    /// satisfied by inheritance from the parent process.
    pub(super) fn sdk_envs(&self) -> Vec<String> {
        self.record()
            .into_iter()
            .filter_map(|line| line.strip_prefix("env:").map(String::from))
            .collect()
    }

    /// The recorded external invocations, in order, with every upstream
    /// argument kept separate: a version containing spaces or parentheses stays
    /// one element, which a joined command line cannot prove.
    pub(super) fn arguments(&self) -> Vec<Vec<String>> {
        let mut invocations: Vec<Vec<String>> = Vec::new();
        for line in self.record() {
            if line == "invocation" {
                invocations.push(Vec::new());
            } else if let Some(argument) = line.strip_prefix("arg:")
                && let Some(current) = invocations.last_mut()
            {
                current.push(argument.to_owned());
            }
        }
        invocations
    }

    /// What upstream read from stdin, in order. `stdin:EOF` proves hapx sent
    /// no answer.
    pub(super) fn stdin_reads(&self) -> Vec<String> {
        self.record()
            .into_iter()
            .filter(|line| line.starts_with("stdin:"))
            .collect()
    }
}

/// The recorded upstream behavior when the SDK agreement is not accepted: the
/// measured prompt on stdout, the agreement plus refusal line on stderr, and the
/// recorded exit code.
#[cfg(unix)]
pub(super) fn gate_body(exit_code: u8) -> String {
    format!("printf '%s' \"{MEASURED_PROMPT}\"\ncat \"$agreement\" >&2\nexit {exit_code}")
}

/// The agreement on stderr without the confirmation prompt, as a version that
/// refuses without asking would report it.
#[cfg(unix)]
pub(super) fn agreement_only_body(exit_code: u8) -> String {
    format!("cat \"$terms\" >&2\nexit {exit_code}")
}

/// A recorded successful download: the target line, an in-place progress
/// segment, and the success line.
#[cfg(unix)]
pub(super) fn download_body() -> String {
    "printf '%s\\n' \"the image will be download to /images/system-image/\"\n\
     printf '%s\\r' \"6.5% (154664191/2368047697 bytes)\"\n\
     printf '%s\\n' \"The image is downloaded successfully.\"\n\
     exit 0"
        .to_owned()
}

/// A recorded acceptance: upstream prints the agreements while it accepts them,
/// and never appends the refusal line.
#[cfg(unix)]
pub(super) fn accept_body() -> String {
    "cat \"$terms\" >&2\n\
     printf '%s\\n' \"All licenses have been automatically accepted.\"\n\
     exit 0"
        .to_owned()
}

/// The agreement text alone, without the refusal line that upstream appends
/// only when it refuses to proceed.
#[cfg(unix)]
fn agreement_terms() -> String {
    let mut text = String::from(AGREEMENT_TITLE);
    while text.len() + FILLER.len() <= MEASURED_STDERR_BYTES - REFUSAL_LINE.len() {
        text.push_str(FILLER);
    }
    text
}

/// The measured stderr of the license gate: 17487 bytes that start with the
/// agreement title and end with the refusal line. The body is synthesized — the
/// upstream agreement text is never committed to this repository.
#[cfg(unix)]
fn measured_agreement() -> String {
    let mut text = agreement_terms();
    let padding = MEASURED_STDERR_BYTES - REFUSAL_LINE.len() - text.len();
    text.push_str(&"x".repeat(padding));
    text.push_str(REFUSAL_LINE);
    assert_eq!(text.len(), MEASURED_STDERR_BYTES);
    text
}

#[cfg(unix)]
const AGREEMENT_TITLE: &str = "HarmonyOS SDK License Agreement\n\n1. Definition\n";

#[cfg(unix)]
const REFUSAL_LINE: &str =
    "---------------------------------------\nPlease agree to the agreement first.\n";

#[cfg(unix)]
const FILLER: &str = "Synthetic filler standing in for the agreement body.\n";
