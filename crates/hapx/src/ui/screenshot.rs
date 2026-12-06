//! Screenshot format and plan ownership.
//!
//! The output extension decides the device snapshot type and byte-level
//! validation. One device-side shell command creates, encodes and removes the
//! snapshot so the CLI does not pay three HDC round trips.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};

use super::transfer::TransferPlan;
use crate::process;

const OUTPUT_MARKER: &str = "__HAPX_SCREENSHOT_OUTPUT__";
const BASE64_UNAVAILABLE: &str = "__HAPX_SCREENSHOT_BASE64_UNAVAILABLE__";
// HDC's process status is not the remote command's status. Snapshot and
// Base64 outcomes therefore travel as explicit stdout status frames.
const SNAPSHOT_STATUS: &str = "__HAPX_SCREENSHOT_SNAPSHOT_STATUS__";
const BASE64_STATUS: &str = "__HAPX_SCREENSHOT_BASE64_STATUS__";

/// The screenshot encodings `hapx ui screenshot` can request and validate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Format {
    Png,
    Jpeg,
}

impl Format {
    pub(crate) fn from_path(path: &Path) -> Result<Self> {
        match path.extension().and_then(|value| value.to_str()) {
            Some(extension) if extension.eq_ignore_ascii_case("png") => Ok(Self::Png),
            Some(extension)
                if extension.eq_ignore_ascii_case("jpg")
                    || extension.eq_ignore_ascii_case("jpeg") =>
            {
                Ok(Self::Jpeg)
            }
            _ => bail!(
                "screenshot output file must use a .png, .jpg, or .jpeg extension: {}",
                path.display()
            ),
        }
    }

    pub(crate) fn remote_suffix(self) -> &'static str {
        match self {
            Self::Png => ".png",
            Self::Jpeg => ".jpeg",
        }
    }

    fn snapshot_type(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpeg",
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Png => "PNG",
            Self::Jpeg => "JPEG",
        }
    }

    pub(crate) fn matches(self, bytes: &[u8]) -> bool {
        match self {
            Self::Png => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
            Self::Jpeg => bytes.starts_with(b"\xff\xd8\xff") && bytes.ends_with(b"\xff\xd9"),
        }
    }
}

/// The screenshot request after clap translation.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Request<'a> {
    pub(crate) path: Option<&'a Path>,
    pub(crate) stdout: bool,
    pub(crate) display: Option<u32>,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct Plan {
    pub(crate) destination: Option<PathBuf>,
    pub(crate) format: Format,
    pub(crate) command: process::CommandSpec,
    pub(crate) fallback: TransferPlan,
}

/// Build the deterministic screenshot plan.
///
/// `--stdout` never names a destination and always requests PNG; a file
/// destination derives its format from the extension and must not already
/// exist. The remote name carries the process id so concurrent invocations
/// cannot collide.
pub(crate) fn plan(
    request: &Request<'_>,
    hdc: &Path,
    serial: &str,
    process_id: u32,
    temp_dir: &Path,
    timestamp: u128,
) -> Result<Plan> {
    let destination = if request.stdout {
        None
    } else {
        Some(
            request
                .path
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from(format!("screenshot-{timestamp}.png"))),
        )
    };
    let format = destination
        .as_deref()
        .map(Format::from_path)
        .transpose()?
        .unwrap_or(Format::Png);
    if let Some(destination) = &destination
        && destination.exists()
    {
        bail!("screenshot file already exists: {}", destination.display());
    }
    let remote = format!(
        "/data/local/tmp/hapx-screenshot-{process_id}{}",
        format.remote_suffix()
    );
    let snapshot = snapshot_args(serial, &remote, request.display, format)
        .into_iter()
        .skip(3)
        .collect::<Vec<_>>()
        .join(" ");
    let script = format!(
        "trap 'rm -f {remote}' EXIT; \
         if ! command -v base64 >/dev/null 2>&1; then printf '%s\\n' '{BASE64_UNAVAILABLE}'; exit 0; fi; \
         hapx_status=0; hapx_log=$({snapshot} 2>&1) || hapx_status=$?; \
         printf '%s\\n' \"$hapx_log\"; printf '\\n{SNAPSHOT_STATUS} %s\\n' \"$hapx_status\"; \
         if [ \"$hapx_status\" -ne 0 ]; then exit 0; fi; \
         printf '\\n{OUTPUT_MARKER}\\n'; base64 {remote} 2>&1; hapx_base64_status=$?; \
         printf '\\n{BASE64_STATUS} %s\\n' \"$hapx_base64_status\""
    );
    let command = process::CommandSpec::new(hdc).args(["-t", serial, "shell", &script]);
    let local = temp_dir.join(format!(
        "hapx-screenshot-{process_id}{}",
        format.remote_suffix()
    ));
    let fallback = TransferPlan {
        create: crate::device::apply_server_reuse(
            &process::CommandSpec::new(hdc).args(snapshot_args(
                serial,
                &remote,
                request.display,
                format,
            )),
        ),
        receive: crate::device::apply_server_reuse(&process::CommandSpec::new(hdc).args([
            std::ffi::OsString::from("-t"),
            std::ffi::OsString::from(serial),
            std::ffi::OsString::from("file"),
            std::ffi::OsString::from("recv"),
            std::ffi::OsString::from(&remote),
            local.as_os_str().to_owned(),
        ])),
        cleanup: crate::device::apply_server_reuse(
            &process::CommandSpec::new(hdc).args(["-t", serial, "shell", "rm", "-f", &remote]),
        ),
        local,
    };
    Ok(Plan {
        destination,
        format,
        command,
        fallback,
    })
}

pub(crate) fn needs_file_fallback(output: &str) -> bool {
    output.contains(BASE64_UNAVAILABLE)
}

pub(crate) fn split_output(output: &str) -> Result<(&str, &str)> {
    let (logs, after_snapshot_status) = output.rsplit_once(SNAPSHOT_STATUS).with_context(|| {
        format!("screenshot command did not return the {SNAPSHOT_STATUS} status")
    })?;
    let (snapshot_status, after_output_marker) =
        after_snapshot_status.split_once('\n').with_context(|| {
            format!("screenshot command returned an incomplete {SNAPSHOT_STATUS} status")
        })?;
    let snapshot_status = parse_status(snapshot_status, SNAPSHOT_STATUS)?;
    if snapshot_status != 0 {
        let diagnostic = logs.trim();
        bail!(
            "screenshot command failed with status {snapshot_status}: {}",
            if diagnostic.is_empty() {
                "snapshot_display returned no diagnostic"
            } else {
                diagnostic
            }
        );
    }
    let (_, payload_and_base64_status) = after_output_marker
        .split_once(OUTPUT_MARKER)
        .with_context(|| {
            format!("screenshot command did not return the {OUTPUT_MARKER} payload")
        })?;
    let (payload, base64_status) = payload_and_base64_status
        .rsplit_once(BASE64_STATUS)
        .with_context(|| format!("screenshot command did not return the {BASE64_STATUS} status"))?;
    let base64_status = parse_status(base64_status, BASE64_STATUS)?;
    if base64_status != 0 {
        let diagnostic = payload.trim();
        bail!(
            "screenshot encoding failed with status {base64_status}: {}",
            if diagnostic.is_empty() {
                "base64 returned no diagnostic"
            } else {
                diagnostic
            }
        );
    }
    Ok((logs.trim(), payload.trim()))
}

fn parse_status(value: &str, marker: &str) -> Result<i32> {
    value
        .trim()
        .parse()
        .with_context(|| format!("screenshot command returned an invalid {marker} status"))
}

pub(crate) fn decode(payload: &str) -> Result<Vec<u8>> {
    let encoded = payload
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect::<Vec<_>>();
    STANDARD
        .decode(encoded)
        .context("screenshot command returned invalid Base64")
}

/// The `snapshot_display` argument vector for one device.
pub(crate) fn snapshot_args(
    serial: &str,
    remote: &str,
    display: Option<u32>,
    format: Format,
) -> Vec<String> {
    let mut args = vec![
        "-t".to_owned(),
        serial.to_owned(),
        "shell".to_owned(),
        "snapshot_display".to_owned(),
    ];
    if let Some(display) = display {
        args.extend(["-i".to_owned(), display.to_string()]);
    }
    args.extend([
        "-f".to_owned(),
        remote.to_owned(),
        "-t".to_owned(),
        format.snapshot_type().to_owned(),
    ]);
    args
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use std::path::{Path, PathBuf};

    use std::fs;

    use super::{Format, Request, decode, plan as build_plan, snapshot_args, split_output};

    #[test]
    fn screenshot_requests_png_for_png_remote_path() {
        assert_eq!(
            snapshot_args("device-1", "/data/local/tmp/hapx.png", None, Format::Png,),
            [
                "-t",
                "device-1",
                "shell",
                "snapshot_display",
                "-f",
                "/data/local/tmp/hapx.png",
                "-t",
                "png",
            ]
        );
    }

    #[test]
    fn screenshot_includes_display_before_output_options() {
        assert_eq!(
            snapshot_args("device-1", "/data/local/tmp/hapx.png", Some(2), Format::Png,),
            [
                "-t",
                "device-1",
                "shell",
                "snapshot_display",
                "-i",
                "2",
                "-f",
                "/data/local/tmp/hapx.png",
                "-t",
                "png",
            ]
        );
    }

    #[test]
    fn screenshot_requests_jpeg_for_jpeg_output() {
        assert_eq!(
            snapshot_args("device-1", "/data/local/tmp/hapx.jpeg", None, Format::Jpeg,),
            [
                "-t",
                "device-1",
                "shell",
                "snapshot_display",
                "-f",
                "/data/local/tmp/hapx.jpeg",
                "-t",
                "jpeg",
            ]
        );
    }

    #[test]
    fn screenshot_format_comes_from_output_extension() {
        assert_eq!(
            Format::from_path(Path::new("shot.PNG")).unwrap(),
            Format::Png
        );
        assert_eq!(
            Format::from_path(Path::new("shot.jpg")).unwrap(),
            Format::Jpeg
        );
        assert_eq!(
            Format::from_path(Path::new("shot.JPEG")).unwrap(),
            Format::Jpeg
        );
        assert!(Format::from_path(Path::new("shot.webp")).is_err());
        assert!(Format::from_path(Path::new("shot")).is_err());
    }

    #[test]
    fn screenshot_format_validates_received_bytes() {
        assert!(Format::Png.matches(b"\x89PNG\r\n\x1a\ncontents"));
        assert!(!Format::Png.matches(b"\xff\xd8\xffcontents\xff\xd9"));
        assert!(Format::Jpeg.matches(b"\xff\xd8\xffcontents\xff\xd9"));
        assert!(!Format::Jpeg.matches(b"\x89PNG\r\n\x1a\ncontents"));
    }

    #[test]
    fn screenshot_plan_builds_one_compound_capture_command() {
        let directory = tempfile::tempdir().unwrap();
        let request = Request {
            path: None,
            stdout: true,
            display: Some(2),
        };
        let plan = build_plan(
            &request,
            Path::new("/sdk/hdc"),
            "device-1",
            42,
            directory.path(),
            1000,
        )
        .unwrap();

        assert_eq!(plan.destination, None);
        assert_eq!(plan.format, Format::Png);
        let script = plan.command.args.last().unwrap().to_string_lossy();
        assert!(script.contains("snapshot_display"));
        assert!(script.contains("-i 2"));
        assert!(script.contains("-t png"));
        assert!(script.contains("base64"));
        assert!(script.contains(super::BASE64_UNAVAILABLE));
        assert!(script.contains("rm -f"));
        assert!(script.contains(super::OUTPUT_MARKER));
        assert!(script.contains(super::SNAPSHOT_STATUS));
        assert!(script.contains(super::BASE64_STATUS));
        assert_eq!(
            plan.fallback.local,
            directory.path().join("hapx-screenshot-42.png")
        );
        assert_eq!(plan.fallback.receive.args[2], "file");
        assert_eq!(plan.fallback.receive.args[3], "recv");

        let path = directory.path().join("shot.jpeg");
        let file_request = Request {
            path: Some(&path),
            stdout: false,
            display: None,
        };
        let file_plan = build_plan(
            &file_request,
            Path::new("/sdk/hdc"),
            "device-1",
            7,
            directory.path(),
            2000,
        )
        .unwrap();
        assert_eq!(file_plan.destination, Some(path.clone()));
        assert_eq!(file_plan.format, Format::Jpeg);
        assert!(
            file_plan
                .command
                .args
                .last()
                .unwrap()
                .to_string_lossy()
                .contains("-t jpeg")
        );
    }

    #[test]
    fn screenshot_plan_defaults_the_filename_and_rejects_existing_outputs() {
        let directory = tempfile::tempdir().unwrap();
        let mut request = Request {
            path: None,
            stdout: false,
            display: None,
        };
        let plan = build_plan(
            &request,
            Path::new("hdc"),
            "device-1",
            1,
            directory.path(),
            12345,
        )
        .unwrap();
        assert_eq!(
            plan.destination,
            Some(PathBuf::from("screenshot-12345.png"))
        );

        let existing = directory.path().join("existing.png");
        fs::write(&existing, b"existing").unwrap();
        request.path = Some(&existing);
        assert!(
            build_plan(
                &request,
                Path::new("hdc"),
                "device-1",
                1,
                directory.path(),
                12345,
            )
            .unwrap_err()
            .to_string()
            .contains("already exists")
        );
    }

    #[test]
    fn screenshot_payload_is_decoded_after_the_private_marker() {
        let bytes = b"\x89PNG\r\n\x1a\npayload";
        let encoded = super::STANDARD.encode(bytes);
        let output = format!(
            "snapshot log\n\n{} 0\n\n{}\n{}\n\n{} 0\n",
            super::SNAPSHOT_STATUS,
            super::OUTPUT_MARKER,
            encoded,
            super::BASE64_STATUS
        );
        let (logs, payload) = split_output(&output).unwrap();
        assert_eq!(logs, "snapshot log");
        assert_eq!(decode(payload).unwrap(), bytes);
        assert!(split_output("snapshot without payload").is_err());
        let invalid_encoding = format!(
            "{} 0\n{}\nnot-base64\n{} 0\n",
            super::SNAPSHOT_STATUS,
            super::OUTPUT_MARKER,
            super::BASE64_STATUS
        );
        let (_, payload) = split_output(&invalid_encoding).unwrap();
        assert!(decode(payload).is_err());
        let failure = split_output(&format!(
            "snapshot unavailable\n\n{} 10\n",
            super::SNAPSHOT_STATUS
        ))
        .unwrap_err();
        assert!(failure.to_string().contains("snapshot unavailable"));
        let encoding_failure = split_output(&format!(
            "{} 0\n{}\nbase64 failed\n{} 1\n",
            super::SNAPSHOT_STATUS,
            super::OUTPUT_MARKER,
            super::BASE64_STATUS
        ))
        .unwrap_err();
        assert!(encoding_failure.to_string().contains("base64 failed"));
        assert!(super::needs_file_fallback(
            "__HAPX_SCREENSHOT_BASE64_UNAVAILABLE__"
        ));
        assert!(!super::needs_file_fallback("other failure"));
    }
}
